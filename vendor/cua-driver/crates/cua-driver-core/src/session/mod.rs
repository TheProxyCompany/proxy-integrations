//! Session lifecycle hooks.
//!
//! The public SDK runtime owns one shared platform registry; the cua-driver
//! daemon and every `cua-driver mcp` proxy consume that runtime downstream. A
//! proxy-minted `session_id` (carried in the daemon request envelope) lets the
//! daemon OWN and CLEAN UP per-session state.
//!
//! Recording ownership lives on the core `RecordingSession` directly. But some
//! session-scoped state is platform-specific (e.g. macOS per-session config
//! overrides in `platform-macos::tools::SessionConfigRegistry`) and the daemon
//! cannot reach into a platform crate's private `ToolState`. This module
//! bridges that gap with a small process-global list
//! of cleanup callbacks: each platform registers a `Fn(&str)` once at startup,
//! and the daemon's `session_end` arm fans the disconnecting `session_id` out
//! to all of them.
//!
//! This mirrors the existing screenshot/AX-snapshot callback pattern in
//! `recording.rs` - a registry-free, platform-pluggable hook set with no
//! reverse coupling from core into the platform crates.

mod cleanup;
mod lifecycle;
#[cfg(test)]
mod tests;

pub use cleanup::*;
use cleanup::{initialize_session_cleanup, mark_session_ended, EndTransition};
pub use lifecycle::*;

use std::collections::{HashMap, HashSet};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex, OnceLock,
};
use std::time::{Duration, Instant};

use cua_driver_contract::{CaptureScope, EscalationReason};

pub const DEFAULT_SESSION_IDLE_TTL: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionDeclaration {
    StartSession,
    ImplicitFirstAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEndReason {
    Explicit,
    IdleTimeout,
    ProcessExit,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureModality {
    Window,
    Desktop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionTransport {
    Cli,
    Daemon,
    McpStdio,
    McpHttp,
}

/// Closed entry-surface category for one explicit session episode. This is
/// deliberately independent from transport: Python and TypeScript SDKs both
/// use the direct daemon transport, while MCP can use stdio or HTTP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionClientKind {
    Cli,
    Direct,
    Mcp,
    PythonSdk,
    TypescriptSdk,
}

pub fn infer_transport_metadata(owner: &str) -> (SessionTransport, SessionClientKind) {
    if owner.contains(":http-") {
        (SessionTransport::McpHttp, SessionClientKind::Mcp)
    } else if owner.contains(":mcp-") {
        (SessionTransport::McpStdio, SessionClientKind::Mcp)
    } else if owner.contains(":cli-") {
        (SessionTransport::Cli, SessionClientKind::Cli)
    } else {
        (SessionTransport::Daemon, SessionClientKind::Direct)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionStartObservation {
    pub declaration: SessionDeclaration,
    pub revived: bool,
    pub transport: SessionTransport,
    pub client_kind: SessionClientKind,
    pub capture_scope: CaptureScope,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionObservationState {
    pub ended: bool,
    pub capture_scope: CaptureScope,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorThemeCategory {
    Default,
    Custom,
    Unknown,
}

/// Platform-neutral, content-free cursor state captured immediately before a
/// session's platform cleanup hooks remove the underlying cursor entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorOutcomeObservation {
    pub observed: bool,
    pub enabled: bool,
    /// True only when the platform render state currently reports visible
    /// pixels for this exact session cursor.
    pub visible: bool,
    pub theme: CursorThemeCategory,
    pub motion_customized: bool,
    pub active_cursor_count: usize,
}

/// Convert platform cursor fields to fixed categories without retaining any
/// raw theme identifier or motion value.
pub fn bounded_cursor_outcome(
    observed: bool,
    enabled: bool,
    visible: bool,
    theme_id: Option<&str>,
    motion_customized: bool,
    active_cursor_count: usize,
) -> CursorOutcomeObservation {
    let theme = if !observed {
        CursorThemeCategory::Unknown
    } else {
        match theme_id.map(str::trim).filter(|value| !value.is_empty()) {
            None | Some("cua.default") => CursorThemeCategory::Default,
            Some(_) => CursorThemeCategory::Custom,
        }
    };
    CursorOutcomeObservation {
        observed,
        enabled: observed && enabled,
        visible: observed && enabled && visible,
        theme,
        motion_customized: observed && motion_customized,
        active_cursor_count,
    }
}

/// Process-local sink for bounded session telemetry.
///
/// `session_id` is supplied only so an observer can update private in-memory
/// state. Implementations must never serialize, hash, log, or otherwise export
/// it. The observation structs and completion outcome contain the complete
/// allowlisted telemetry boundary.
pub trait SessionObserver: Send + Sync + 'static {
    fn on_session_started(&self, session_id: &str, observation: SessionStartObservation);
    fn on_tool_completed(
        &self,
        session_id: &str,
        transport: SessionTransport,
        computer_action: bool,
        capture_modality: Option<CaptureModality>,
        escalation_reason: Option<EscalationReason>,
        outcome: &crate::server::ToolCompletionObservation,
    );
    fn on_session_ended(
        &self,
        session_id: &str,
        reason: SessionEndReason,
        cursor: Option<CursorOutcomeObservation>,
    );
}

static SESSION_OBSERVER: OnceLock<Arc<dyn SessionObserver>> = OnceLock::new();
type CursorOutcomeReader = Arc<dyn Fn(&str) -> CursorOutcomeObservation + Send + Sync>;
static CURSOR_OUTCOME_READERS: OnceLock<Mutex<HashMap<u64, CursorOutcomeReader>>> = OnceLock::new();
static NEXT_CURSOR_OUTCOME_READER_ID: AtomicU64 = AtomicU64::new(1);
type RecordingStateReader = Arc<dyn Fn(&str) -> bool + Send + Sync>;
static RECORDING_STATE_READERS: OnceLock<Mutex<HashMap<u64, RecordingStateReader>>> =
    OnceLock::new();
static NEXT_RECORDING_STATE_READER_ID: AtomicU64 = AtomicU64::new(1);

pub fn set_session_observer(observer: Arc<dyn SessionObserver>) -> bool {
    SESSION_OBSERVER.set(observer).is_ok()
}

/// Register the platform's bounded cursor-state reader. The raw session key is
/// used only for the synchronous process-local lookup; the callback returns a
/// struct that cannot contain raw cursor values.
pub fn set_cursor_outcome_reader(reader: CursorOutcomeReader) -> bool {
    CURSOR_OUTCOME_READERS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap()
        .insert(0, reader);
    true
}

pub fn register_scoped_cursor_outcome_reader(
    reader: CursorOutcomeReader,
) -> CursorOutcomeReaderRegistration {
    let id = NEXT_CURSOR_OUTCOME_READER_ID.fetch_add(1, Ordering::Relaxed);
    CURSOR_OUTCOME_READERS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap()
        .insert(id, reader);
    CursorOutcomeReaderRegistration { id }
}

pub struct CursorOutcomeReaderRegistration {
    id: u64,
}

impl Drop for CursorOutcomeReaderRegistration {
    fn drop(&mut self) {
        if let Some(readers) = CURSOR_OUTCOME_READERS.get() {
            readers.lock().unwrap().remove(&self.id);
        }
    }
}

pub fn register_scoped_recording_state_reader(
    reader: RecordingStateReader,
) -> RecordingStateReaderRegistration {
    let id = NEXT_RECORDING_STATE_READER_ID.fetch_add(1, Ordering::Relaxed);
    RECORDING_STATE_READERS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap()
        .insert(id, reader);
    RecordingStateReaderRegistration { id }
}

pub struct RecordingStateReaderRegistration {
    id: u64,
}

impl Drop for RecordingStateReaderRegistration {
    fn drop(&mut self) {
        if let Some(readers) = RECORDING_STATE_READERS.get() {
            readers.lock().unwrap().remove(&self.id);
        }
    }
}

pub fn cursor_visible(session_id: &str) -> bool {
    CURSOR_OUTCOME_READERS
        .get()
        .map(|readers| {
            readers.lock().unwrap().values().any(|reader| {
                let outcome = reader(session_id);
                outcome.visible
            })
        })
        .unwrap_or(false)
}

pub fn recording_active(session_id: &str) -> bool {
    RECORDING_STATE_READERS
        .get()
        .map(|readers| {
            readers
                .lock()
                .unwrap()
                .values()
                .any(|reader| reader(session_id))
        })
        .unwrap_or(false)
}

/// Private per-call context. The raw caller session id never crosses into a
/// serialized observation; it is retained only until the bounded completion
/// callback updates the process-local aggregate.
pub struct SessionToolContext {
    session_id: String,
    transport: SessionTransport,
    computer_action: bool,
    capture_modality: Option<CaptureModality>,
    escalation_reason: Option<EscalationReason>,
}

impl SessionToolContext {
    pub fn complete(self, outcome: &crate::server::ToolCompletionObservation) {
        if let Some(observer) = SESSION_OBSERVER.get() {
            observer.on_tool_completed(
                &self.session_id,
                self.transport,
                self.computer_action,
                self.capture_modality,
                self.escalation_reason,
                outcome,
            );
        }
    }
}

/// Last-activity timestamp per live lifecycle session. Only an admitted,
/// session-requiring call that reaches dispatch refreshes this timestamp.
/// Transport close remains an immediate cleanup path; idle eviction is the
/// crash and inactivity fallback. `"default"` and empty ids are never tracked.
static SESSION_ACTIVITY: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();

#[derive(Debug, Clone)]
struct LifecycleRecord {
    public_label: Option<String>,
    implicit: bool,
    owner_transport: String,
    transport: SessionTransport,
    client_kind: SessionClientKind,
    started_at: Instant,
    /// Trusted host override. Ordinary sessions use the runtime sweep's
    /// default TTL so tests and process-level configuration can still supply
    /// that fallback.
    idle_ttl: Option<Duration>,
    in_flight: usize,
    pending_end: Option<SessionEndReason>,
}

static LIFECYCLE_RECORDS: OnceLock<Mutex<HashMap<String, LifecycleRecord>>> = OnceLock::new();

fn lifecycle_records() -> &'static Mutex<HashMap<String, LifecycleRecord>> {
    LIFECYCLE_RECORDS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn activity() -> &'static Mutex<HashMap<String, Instant>> {
    SESSION_ACTIVITY.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Whether `id` is a real, trackable session id (not the anonymous fallback).
fn is_trackable(id: &str) -> bool {
    !id.is_empty() && id != "default"
}

/// Begin bounded observation for a known tool call carrying a public,
/// caller-declared `session`. Reserved `_session_id` fallbacks and anonymous
/// identities are deliberately ignored.
pub fn begin_tool_call(
    tool_name: &str,
    args: &serde_json::Value,
    known_tool: bool,
    transport: SessionTransport,
    client_kind: SessionClientKind,
) -> Option<SessionToolContext> {
    begin_tool_call_with_state(tool_name, args, known_tool, transport, client_kind, None)
}

/// Begin observation with a runtime-owner-provided view of session
/// state. Runtime owners use this seam because their mutable scope and
/// tombstone state is keyed by a private runtime generation, while telemetry
/// must continue to report the caller's stable public session label.
pub fn begin_tool_call_with_state(
    tool_name: &str,
    args: &serde_json::Value,
    known_tool: bool,
    transport: SessionTransport,
    client_kind: SessionClientKind,
    observed_state: Option<SessionObservationState>,
) -> Option<SessionToolContext> {
    if !known_tool {
        return None;
    }
    let session_id = ["session", "_session_id"].into_iter().find_map(|key| {
        args.get(key)
            .and_then(serde_json::Value::as_str)
            .filter(|id| is_trackable(id))
    })?;
    let is_start = tool_name == "start_session";
    let is_end = tool_name == "end_session";
    let ended = observed_state
        .map(|state| state.ended)
        .unwrap_or_else(|| is_session_ended(session_id));
    let revived = is_start && ended;
    if ended && !is_start {
        return None;
    }

    let capture_scope = if is_start {
        args.get("capture_scope")
            .cloned()
            .and_then(|value| serde_json::from_value(value).ok())
            .unwrap_or_default()
    } else {
        observed_state
            .map(|state| state.capture_scope)
            .or_else(|| crate::capture_scope::get_session(session_id).map(|state| state.policy))
            .unwrap_or_default()
    };
    let escalation_reason = (tool_name == "escalate_session")
        .then(|| args.get("reason").cloned())
        .flatten()
        .and_then(|value| serde_json::from_value(value).ok());
    let capture_modality = capture_modality_for(tool_name, args);
    if !is_end {
        if let Some(observer) = SESSION_OBSERVER.get() {
            observer.on_session_started(
                session_id,
                SessionStartObservation {
                    declaration: if is_start {
                        SessionDeclaration::StartSession
                    } else {
                        SessionDeclaration::ImplicitFirstAction
                    },
                    revived,
                    transport,
                    client_kind,
                    capture_scope,
                },
            );
        }
    }

    SESSION_OBSERVER.get().map(|_| SessionToolContext {
        session_id: session_id.to_owned(),
        transport,
        computer_action: crate::server::is_computer_action(
            tool_name,
            crate::server::tool_operation(tool_name, Some(args)),
        ),
        capture_modality,
        escalation_reason,
    })
}

fn capture_modality_for(tool_name: &str, args: &serde_json::Value) -> Option<CaptureModality> {
    if let Some(kind) = args
        .get("target")
        .and_then(serde_json::Value::as_object)
        .and_then(|target| target.get("kind"))
        .and_then(serde_json::Value::as_str)
    {
        return match kind {
            "window" => Some(CaptureModality::Window),
            "desktop" => Some(CaptureModality::Desktop),
            _ => None,
        };
    }
    if let Some(scope) = args.get("scope").and_then(serde_json::Value::as_str) {
        return match scope {
            "window" => Some(CaptureModality::Window),
            "desktop" => Some(CaptureModality::Desktop),
            _ => None,
        };
    }
    if args.get("pid").is_some_and(serde_json::Value::is_number)
        || args
            .get("window_id")
            .is_some_and(serde_json::Value::is_number)
    {
        return Some(CaptureModality::Window);
    }
    match tool_name {
        "get_window_state" => Some(CaptureModality::Window),
        "get_desktop_state" | "get_screen_size" | "get_cursor_position" => {
            Some(CaptureModality::Desktop)
        }
        _ => None,
    }
}

/// Session ids that have already had their `session_end` fired. Dedupes the
/// control-connection EOF teardown (the reaper) against any stray legacy
/// `session_end` method that a mixed-version (new proxy / old proxy) rollout
/// might still send - `fire_session_end` is the single fan-out point and must
/// be idempotent because the overlay Remove + recording stop must run exactly
/// once. Growth is bounded (one short string per ended session over the
/// daemon's lifetime); eviction is a deliberate non-blocking follow-up.
static ENDED_SESSIONS: OnceLock<Mutex<HashMap<String, Option<String>>>> = OnceLock::new();
/// Tombstoned unnamed transport sessions whose episode ended only because the
/// idle sweep reclaimed it. Mutated only while holding the `ENDED_SESSIONS`
/// lock, and meaningful only while the matching tombstone exists.
static IDLE_ENDED_SESSIONS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
/// Runtime generations that have received terminal revoke-all.
///
/// This latch is intentionally independent of grants and public session
/// labels. Once set, every later dispatch owned by the same runtime
/// generation fails closed until that runtime is destroyed.
static SUSPENDED_RUNTIME_SCOPES: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

fn ended_sessions() -> &'static Mutex<HashMap<String, Option<String>>> {
    ENDED_SESSIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn idle_ended_sessions() -> &'static Mutex<HashSet<String>> {
    IDLE_ENDED_SESSIONS.get_or_init(|| Mutex::new(HashSet::new()))
}

fn suspended_runtime_scopes() -> &'static Mutex<HashSet<String>> {
    SUSPENDED_RUNTIME_SCOPES.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Terminally suspend authorization for one private runtime generation.
///
/// The opaque scope is generated inside Cua and is never accepted from a
/// public tool argument.
pub fn suspend_runtime_scope(runtime_scope: &str) -> bool {
    suspended_runtime_scopes()
        .lock()
        .unwrap()
        .insert(runtime_scope.to_owned())
}

pub fn is_runtime_scope_suspended(runtime_scope: &str) -> bool {
    suspended_runtime_scopes()
        .lock()
        .unwrap()
        .contains(runtime_scope)
}

/// Forget a suspend latch only when its owning runtime is being destroyed.
pub fn forget_suspended_runtime_scope(runtime_scope: &str) -> bool {
    suspended_runtime_scopes()
        .lock()
        .unwrap()
        .remove(runtime_scope)
}

pub(crate) fn public_session_label(session_id: &str) -> &str {
    let Some(rest) = session_id.strip_prefix("__cua_runtime_") else {
        return session_id;
    };
    let Some((scope, public)) = rest.split_once(':') else {
        return session_id;
    };
    if scope.len() == 32 && scope.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        public
    } else {
        session_id
    }
}

/// Whether `fire_session_end` has already run for this `session_id`. The
/// daemon-side authority for "this session is permanently gone"; the macOS
/// overlay keeps its own render-side tombstone keyed on the same id.
pub fn is_session_ended(session_id: &str) -> bool {
    ended_sessions().lock().unwrap().contains_key(session_id)
}

pub fn is_session_terminal(session_id: &str) -> bool {
    let ended = ended_sessions().lock().unwrap();
    ended.contains_key(session_id) && !idle_ended_sessions().lock().unwrap().contains(session_id)
}

/// Whether an ended lifecycle id is the owner transport's own session,
/// reclaimed only by the idle sweep, so that transport's next
/// session-requiring call recreates it instead of being refused. Sessions
/// named apart from their transport, explicit ends, and transport exits
/// always return `false`.
pub fn recreates_on_next_call(session_id: &str, owner_transport: &str) -> bool {
    if session_id != owner_transport {
        return false;
    }
    let ended = ended_sessions().lock().unwrap();
    ended
        .get(session_id)
        .is_some_and(|owner| owner.as_deref() == Some(owner_transport))
        && idle_ended_sessions().lock().unwrap().contains(session_id)
}

/// Whether termination has been requested for a runtime-private lifecycle.
///
/// Long-running adapters may use this to relinquish held input before their
/// dispatch guard drops. Cleanup hooks still run only after admitted work has
/// unwound. This read-only cancellation signal neither grants authority nor
/// revives a session; callers must use the registry's private id, not a label.
pub fn is_session_ending(session_id: &str) -> bool {
    // Match admission/termination lock order and observe pending termination
    // and completed termination in one read-side critical section.
    let ended = ended_sessions().lock().unwrap();
    ended.contains_key(session_id)
        || lifecycle_records()
            .lock()
            .unwrap()
            .get(session_id)
            .is_some_and(|record| record.pending_end.is_some())
}

/// Revive a previously-ended session id by clearing its tombstone, so a fresh
/// `start_session` with a recycled id works as a caller would expect: the id
/// becomes live again and its actions stop being rejected by the resurrection
/// guard. Returns whether the id had actually been ended (i.e. was revived).
///
/// This is the deliberate, EXPLICIT counterpart to the resurrection guard. The
/// guard exists so a *stray late action* on a dead id can't silently re-create
/// session-owned state; reviving requires an explicit `start_session` re-declare
/// of the same id, which is exactly what a caller reusing an id intends. No-op
/// for the anonymous fallback (`"default"` / empty), which is never tracked.
pub fn revive_session(session_id: &str) -> bool {
    if !is_trackable(session_id) {
        return false;
    }
    if !retry_session_cleanup(session_id).complete {
        return false;
    }
    let mut ended = ended_sessions().lock().unwrap();
    idle_ended_sessions().lock().unwrap().remove(session_id);
    ended.remove(session_id).is_some()
}

/// Owner-checked revival used by the public `start_session` tool. A public
/// label is never proof that a new transport owns a prior episode: only the
/// transport that ended the episode may revive it without a separate trusted
/// host resume proof.
pub fn revive_session_for_owner(
    session_id: &str,
    owner_transport: &str,
) -> Result<bool, &'static str> {
    if !is_trackable(session_id) {
        return Ok(false);
    }

    // Validate ownership before running any cleanup callback. A caller that
    // merely guesses another transport's public label must not be able to
    // trigger work for that lifecycle episode.
    {
        let ended = ended_sessions().lock().unwrap();
        let Some(ended_owner) = ended.get(session_id) else {
            return Ok(false);
        };
        match ended_owner.as_deref() {
            Some(owner) if owner != owner_transport => {
                return Err("session is not available to this transport");
            }
            // Legacy tombstones did not retain ownership. Allow only the
            // direct runtime shape where the trusted owner key and lifecycle
            // id coincide; transport-backed callers fail closed.
            None if owner_transport != session_id => {
                return Err("session is not available to this transport");
            }
            _ => {}
        }
    }

    if !retry_session_cleanup(session_id).complete {
        return Err("session cleanup is incomplete; retry end_session before revival");
    }

    // Recheck after cleanup because another thread may have completed the
    // revival while callbacks were running.
    let mut ended = ended_sessions().lock().unwrap();
    let Some(ended_owner) = ended.get(session_id) else {
        return Ok(false);
    };
    match ended_owner.as_deref() {
        Some(owner) if owner != owner_transport => {
            Err("session is not available to this transport")
        }
        None if owner_transport != session_id => Err("session is not available to this transport"),
        _ => {
            ended.remove(session_id);
            idle_ended_sessions().lock().unwrap().remove(session_id);
            Ok(true)
        }
    }
}

/// Record activity for an explicit runtime-private session id, resetting its
/// idle-TTL clock. Called at the authorized registry boundary after public
/// arguments have been mapped into their owning runtime namespace. No-op for
/// the anonymous fallback (`"default"` / empty) and for a session that has
/// already ended (so a late in-flight call can't resurrect a reaped session's
/// TTL entry).
pub fn touch_session(session_id: &str) {
    if !is_trackable(session_id) || is_session_ended(session_id) {
        return;
    }
    activity()
        .lock()
        .unwrap()
        .insert(session_id.to_owned(), Instant::now());
}

#[doc(hidden)]
pub fn has_session_activity(session_id: &str) -> bool {
    activity().lock().unwrap().contains_key(session_id)
}

#[doc(hidden)]
pub fn session_idle_duration(session_id: &str) -> Option<Duration> {
    activity()
        .lock()
        .unwrap()
        .get(session_id)
        .map(Instant::elapsed)
}

/// End a session explicitly (the `end_session` tool / `session end` CLI verb):
/// drop its idle-TTL entry and fan `fire_session_end` out to every cleanup hook
/// (overlay remove, recording stop, config-override clear). Idempotent via
/// `fire_session_end`'s dedupe. No-op for the anonymous fallback.
pub fn end_session(session_id: &str) {
    end_session_with_reason(session_id, SessionEndReason::Explicit);
}

fn end_session_with_reason(session_id: &str, reason: SessionEndReason) {
    if !is_trackable(session_id) {
        return;
    }
    let defer = {
        let mut records = lifecycle_records().lock().unwrap();
        match records.get_mut(session_id) {
            Some(record) if record.in_flight > 0 => {
                record.pending_end.get_or_insert(reason);
                true
            }
            _ => false,
        }
    };
    if defer {
        return;
    }
    finish_session_end(session_id, reason);
}

fn finish_session_end(session_id: &str, reason: SessionEndReason) {
    let transition = mark_session_ended(session_id, None, reason);
    let mut cursor_readers = CURSOR_OUTCOME_READERS
        .get()
        .map(|readers| {
            readers
                .lock()
                .unwrap()
                .iter()
                .map(|(id, reader)| (*id, reader.clone()))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    cursor_readers.sort_by_key(|(id, _)| *id);
    let mut fallback = None;
    let cursor = cursor_readers.into_iter().find_map(|(_, reader)| {
        let outcome = reader(session_id);
        if outcome.observed {
            Some(outcome)
        } else {
            fallback.get_or_insert(outcome);
            None
        }
    });
    let cursor = cursor.or(fallback);
    if !matches!(transition, EndTransition::Unchanged) {
        initialize_session_cleanup(session_id);
    }
    let _ = retry_session_cleanup(session_id);
    if matches!(transition, EndTransition::First) {
        if let Some(observer) = SESSION_OBSERVER.get() {
            observer.on_session_ended(public_session_label(session_id), reason, cursor);
        }
    }
}

/// End every session whose last activity is older than `ttl`, returning the ids
/// ended. This is the idle-TTL sweep the daemon runs periodically: a
/// caller-declared session is no longer tied to a connection's lifetime, so a
/// run that finishes (or crashes) without calling `end_session` is reclaimed
/// here instead of leaking its cursor / recording. Sessions touched within the
/// TTL are left untouched.
pub fn evict_idle(ttl: Duration) -> Vec<String> {
    let now = Instant::now();
    let lifecycle = lifecycle_records()
        .lock()
        .unwrap()
        .iter()
        .map(|(id, record)| (id.clone(), (record.in_flight, record.idle_ttl)))
        .collect::<HashMap<_, _>>();
    let stale: Vec<String> = {
        let map = activity().lock().unwrap();
        map.iter()
            .filter(|(id, last)| {
                let (in_flight, session_ttl) = lifecycle.get(*id).copied().unwrap_or_default();
                now.duration_since(**last) >= session_ttl.unwrap_or(ttl) && in_flight == 0
            })
            .map(|(id, _)| id.clone())
            .collect()
    };
    for id in &stale {
        end_session_with_reason(id, SessionEndReason::IdleTimeout);
    }
    stale
}

/// Runtime-scoped form of [`evict_idle`]. The namespace prefix is minted by
/// the trusted runtime and never accepted from a tool argument.
pub fn evict_idle_with_prefix(ttl: Duration, prefix: &str) -> Vec<String> {
    let now = Instant::now();
    let lifecycle = lifecycle_records()
        .lock()
        .unwrap()
        .iter()
        .map(|(id, record)| (id.clone(), (record.in_flight, record.idle_ttl)))
        .collect::<HashMap<_, _>>();
    let stale: Vec<String> = {
        let map = activity().lock().unwrap();
        map.iter()
            .filter(|(id, last)| {
                let (in_flight, session_ttl) = lifecycle.get(*id).copied().unwrap_or_default();
                id.starts_with(prefix)
                    && now.duration_since(**last) >= session_ttl.unwrap_or(ttl)
                    && in_flight == 0
            })
            .map(|(id, _)| id.clone())
            .collect()
    };
    for id in &stale {
        end_session_with_reason(id, SessionEndReason::IdleTimeout);
    }
    stale
}

/// Number of sessions with a live idle-TTL entry. Diagnostics only.
pub fn active_session_count() -> usize {
    activity().lock().unwrap().len()
}
