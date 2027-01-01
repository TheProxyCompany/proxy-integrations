use super::{
    activity, end_session, ended_sessions, idle_ended_sessions, lifecycle_records,
    SessionEndReason, CURSOR_OUTCOME_READERS, ENDED_SESSIONS, IDLE_ENDED_SESSIONS,
    LIFECYCLE_RECORDS, RECORDING_STATE_READERS, SESSION_ACTIVITY, SUSPENDED_RUNTIME_SCOPES,
};
use std::collections::{HashMap, HashSet};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex, OnceLock,
};

type SessionEndHook = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;
type SessionReviveHook = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCleanupFailure {
    pub hook: String,
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCleanupReport {
    pub complete: bool,
    pub in_progress: bool,
    pub failures: Vec<SessionCleanupFailure>,
}

#[derive(Clone)]
struct RegisteredSessionEndHook {
    name: String,
    callback: SessionEndHook,
}

struct SessionCleanupProgress {
    hooks: Vec<(u64, RegisteredSessionEndHook)>,
    completed: HashSet<u64>,
    failures: Vec<SessionCleanupFailure>,
    running: bool,
}

static SESSION_END_HOOKS: OnceLock<Mutex<HashMap<u64, RegisteredSessionEndHook>>> = OnceLock::new();
static NEXT_SESSION_END_HOOK_ID: AtomicU64 = AtomicU64::new(1);
static SESSION_CLEANUP_PROGRESS: OnceLock<Mutex<HashMap<String, SessionCleanupProgress>>> =
    OnceLock::new();
static SESSION_REVIVE_HOOKS: OnceLock<Mutex<HashMap<u64, SessionReviveHook>>> = OnceLock::new();
static NEXT_SESSION_REVIVE_HOOK_ID: AtomicU64 = AtomicU64::new(1);

fn hooks() -> &'static Mutex<HashMap<u64, RegisteredSessionEndHook>> {
    SESSION_END_HOOKS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cleanup_progress() -> &'static Mutex<HashMap<String, SessionCleanupProgress>> {
    SESSION_CLEANUP_PROGRESS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn revive_hooks() -> &'static Mutex<HashMap<u64, SessionReviveHook>> {
    SESSION_REVIVE_HOOKS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Register a callback invoked with the disconnecting `session_id` whenever a
/// session ends (graceful proxy EOF → daemon `session_end`). Each platform
/// registers its session-scoped cleanup here once at startup. Idempotency and
/// "unknown session id" tolerance are the hook's responsibility - `session_end`
/// fires once per proxy exit, but a hook should treat a clear of an unseen id
/// as a no-op.
pub fn register_session_end_hook(hook: impl Fn(&str) + Send + Sync + 'static) {
    std::mem::forget(register_scoped_session_end_hook(hook));
}

/// Register a runtime-owned cleanup hook. Dropping the returned guard removes
/// the callback, preventing create/shutdown cycles from accumulating stale
/// platform and browser hooks.
pub fn register_scoped_session_end_hook(
    hook: impl Fn(&str) + Send + Sync + 'static,
) -> SessionEndHookRegistration {
    register_scoped_fallible_session_end_hook("session_state", move |session_id| {
        hook(session_id);
        Ok(())
    })
}

/// Register a named cleanup hook whose failure is retained for bounded retry.
/// A successful hook is never run twice for the same lifecycle episode.
pub fn register_scoped_fallible_session_end_hook(
    name: impl Into<String>,
    hook: impl Fn(&str) -> Result<(), String> + Send + Sync + 'static,
) -> SessionEndHookRegistration {
    let id = NEXT_SESSION_END_HOOK_ID.fetch_add(1, Ordering::Relaxed);
    hooks().lock().unwrap().insert(
        id,
        RegisteredSessionEndHook {
            name: name.into(),
            callback: Arc::new(hook),
        },
    );
    SessionEndHookRegistration { id }
}

pub struct SessionEndHookRegistration {
    id: u64,
}

impl Drop for SessionEndHookRegistration {
    fn drop(&mut self) {
        hooks().lock().unwrap().remove(&self.id);
    }
}

/// Register a runtime-owned callback for a successful explicit revival.
/// Dropping the returned guard removes the callback.
pub fn register_scoped_session_revive_hook(
    hook: impl Fn(&str) + Send + Sync + 'static,
) -> SessionReviveHookRegistration {
    let id = NEXT_SESSION_REVIVE_HOOK_ID.fetch_add(1, Ordering::Relaxed);
    revive_hooks().lock().unwrap().insert(id, Arc::new(hook));
    SessionReviveHookRegistration { id }
}

pub struct SessionReviveHookRegistration {
    id: u64,
}

impl Drop for SessionReviveHookRegistration {
    fn drop(&mut self) {
        revive_hooks().lock().unwrap().remove(&self.id);
    }
}

/// Notify session-owned subsystems after `start_session` has successfully
/// revived and rebound a recycled id. Unlike [`revive_session`], this does not
/// alter core lifecycle state; it fans the completed transition out to
/// platform-owned tombstones.
pub fn fire_session_revive(session_id: &str) {
    let owner = lifecycle_records()
        .lock()
        .unwrap()
        .get(session_id)
        .map(|record| record.owner_transport.clone());
    if let Some(owner) = owner {
        let _ = fire_session_revive_for_owner(session_id, &owner);
    }
}

/// Notify render-side owners only while the revived episode is still live and
/// owned by the same transport. Holding the tombstone lock across callbacks
/// orders a racing end after revival, so its cleanup cannot be followed by a
/// late overlay resurrection.
pub fn fire_session_revive_for_owner(session_id: &str, owner_transport: &str) -> bool {
    let registered = revive_hooks()
        .lock()
        .unwrap()
        .values()
        .cloned()
        .collect::<Vec<_>>();
    let ended = ended_sessions().lock().unwrap();
    if ended.contains_key(session_id)
        || !lifecycle_records()
            .lock()
            .unwrap()
            .get(session_id)
            .is_some_and(|record| {
                record.owner_transport == owner_transport && record.pending_end.is_none()
            })
    {
        return false;
    }
    for hook in registered {
        hook(session_id);
    }
    true
}

#[doc(hidden)]
pub fn session_end_hook_count() -> usize {
    hooks().lock().unwrap().len()
}

/// Release process-global session storage after the standalone daemon has
/// stopped all connection tasks and destroyed its only SDK runtime.
#[doc(hidden)]
pub fn release_process_state_for_shutdown() {
    if let Some(readers) = CURSOR_OUTCOME_READERS.get() {
        let mut readers = readers.lock().unwrap();
        readers.clear();
        readers.shrink_to_fit();
    }
    if let Some(readers) = RECORDING_STATE_READERS.get() {
        let mut readers = readers.lock().unwrap();
        readers.clear();
        readers.shrink_to_fit();
    }
    if let Some(registered) = SESSION_END_HOOKS.get() {
        let mut registered = registered.lock().unwrap();
        registered.clear();
        registered.shrink_to_fit();
    }
    if let Some(registered) = SESSION_REVIVE_HOOKS.get() {
        let mut registered = registered.lock().unwrap();
        registered.clear();
        registered.shrink_to_fit();
    }
    if let Some(progress) = SESSION_CLEANUP_PROGRESS.get() {
        let mut progress = progress.lock().unwrap();
        progress.clear();
        progress.shrink_to_fit();
    }
    if let Some(activity) = SESSION_ACTIVITY.get() {
        let mut activity = activity.lock().unwrap();
        activity.clear();
        activity.shrink_to_fit();
    }
    if let Some(records) = LIFECYCLE_RECORDS.get() {
        let mut records = records.lock().unwrap();
        records.clear();
        records.shrink_to_fit();
    }
    if let Some(ended) = ENDED_SESSIONS.get() {
        let mut ended = ended.lock().unwrap();
        ended.clear();
        ended.shrink_to_fit();
        if let Some(idle_ended) = IDLE_ENDED_SESSIONS.get() {
            let mut idle_ended = idle_ended.lock().unwrap();
            idle_ended.clear();
            idle_ended.shrink_to_fit();
        }
    }
    if let Some(scopes) = SUSPENDED_RUNTIME_SCOPES.get() {
        let mut scopes = scopes.lock().unwrap();
        scopes.clear();
        scopes.shrink_to_fit();
    }
}

/// Fan a session-end out to every registered cleanup hook. Called by the daemon
/// on control-connection EOF (the reaper) and by the legacy `session_end` method
/// arm. Returns `true` only on the first end. Making an idle end terminal
/// runs cleanup again for resources retained across implicit-session idle eviction.
pub fn fire_session_end(session_id: &str) -> bool {
    fire_session_end_for_owner(session_id, None)
}

fn fire_session_end_for_owner(session_id: &str, owner_transport: Option<&str>) -> bool {
    let transition = mark_session_ended(session_id, owner_transport, SessionEndReason::Unknown);
    if !matches!(transition, EndTransition::Unchanged) {
        initialize_session_cleanup(session_id);
    }
    let _ = retry_session_cleanup(session_id);
    matches!(transition, EndTransition::First)
}

pub(super) enum EndTransition {
    First,
    IdleToTerminal,
    Unchanged,
}

/// Atomically remove a live lifecycle record and install its tombstone.
///
/// Hooks run after this short critical section. Keeping this transition under
/// the same lock order as dispatch admission prevents a racing first action
/// from recreating a record immediately before or after termination.
pub(super) fn mark_session_ended(
    session_id: &str,
    owner_transport: Option<&str>,
    reason: SessionEndReason,
) -> EndTransition {
    activity().lock().unwrap().remove(session_id);
    let mut ended = ended_sessions().lock().unwrap();
    let record = lifecycle_records().lock().unwrap().remove(session_id);
    // Only the transport's own session, reclaimed for inactivity, is
    // recreated on its next call, whether or not the host attached a display
    // label. Sessions named apart from their transport and every other end
    // reason keep the resurrection guard until an explicit start_session.
    let idle_implicit = reason == SessionEndReason::IdleTimeout
        && record
            .as_ref()
            .is_some_and(|record| record.owner_transport == session_id);
    let mut idle_ended = idle_ended_sessions().lock().unwrap();
    if ended.contains_key(session_id) {
        // A later explicit or transport end makes an idle end terminal.
        if reason != SessionEndReason::IdleTimeout && idle_ended.remove(session_id) {
            EndTransition::IdleToTerminal
        } else {
            EndTransition::Unchanged
        }
    } else {
        ended.insert(
            session_id.to_owned(),
            owner_transport
                .map(str::to_owned)
                .or(record.map(|record| record.owner_transport)),
        );
        if idle_implicit {
            idle_ended.insert(session_id.to_owned());
        } else {
            idle_ended.remove(session_id);
        }
        EndTransition::First
    }
}

pub(super) fn initialize_session_cleanup(session_id: &str) {
    crate::capture_scope::clear_session(session_id);
    let mut registered = hooks()
        .lock()
        .unwrap()
        .iter()
        .map(|(id, hook)| (*id, hook.clone()))
        .collect::<Vec<_>>();
    registered.sort_by_key(|(id, _)| *id);
    cleanup_progress().lock().unwrap().insert(
        session_id.to_owned(),
        SessionCleanupProgress {
            hooks: registered,
            completed: HashSet::new(),
            failures: Vec::new(),
            running: false,
        },
    );
}

/// Retry only the cleanup hooks that have not yet succeeded for this ended
/// lifecycle episode. Panics are converted to structured failures so another
/// explicit end can retry them instead of losing cleanup state.
pub fn retry_session_cleanup(session_id: &str) -> SessionCleanupReport {
    let work = {
        let mut all = cleanup_progress().lock().unwrap();
        let Some(progress) = all.get_mut(session_id) else {
            return SessionCleanupReport {
                complete: true,
                in_progress: false,
                failures: Vec::new(),
            };
        };
        if progress.running {
            return SessionCleanupReport {
                complete: false,
                in_progress: true,
                failures: progress.failures.clone(),
            };
        }
        progress.running = true;
        progress
            .hooks
            .iter()
            .filter(|(id, _)| !progress.completed.contains(id))
            .cloned()
            .collect::<Vec<_>>()
    };

    let mut successes = Vec::new();
    let mut failures = Vec::new();
    for (id, hook) in work {
        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (hook.callback)(session_id)));
        match result {
            Ok(Ok(())) => successes.push(id),
            Ok(Err(error)) => failures.push(SessionCleanupFailure {
                hook: hook.name,
                error,
            }),
            Err(_) => failures.push(SessionCleanupFailure {
                hook: hook.name,
                error: "cleanup hook panicked".into(),
            }),
        }
    }

    let mut all = cleanup_progress().lock().unwrap();
    let Some(progress) = all.get_mut(session_id) else {
        return SessionCleanupReport {
            complete: true,
            in_progress: false,
            failures: Vec::new(),
        };
    };
    progress.completed.extend(successes);
    progress.failures = failures;
    progress.running = false;
    let complete = progress.completed.len() == progress.hooks.len();
    let failures = progress.failures.clone();
    if complete {
        all.remove(session_id);
    }
    SessionCleanupReport {
        complete,
        in_progress: false,
        failures,
    }
}

/// Inspect cleanup progress without starting another attempt.
///
/// Lifecycle tools use this after requesting an end so one public call runs
/// each unfinished hook at most once. A later explicit `end_session` call is
/// the bounded retry boundary for hooks that failed.
pub fn session_cleanup_status(session_id: &str) -> SessionCleanupReport {
    let all = cleanup_progress().lock().unwrap();
    let Some(progress) = all.get(session_id) else {
        return SessionCleanupReport {
            complete: true,
            in_progress: false,
            failures: Vec::new(),
        };
    };
    SessionCleanupReport {
        complete: progress.completed.len() == progress.hooks.len(),
        in_progress: progress.running,
        failures: progress.failures.clone(),
    }
}

/// Revoke every currently tracked session. This is intentionally callable by
/// a local operator control path without requiring an authorization grant:
/// revocation can only remove authority, never create it.
pub fn revoke_all_sessions() -> usize {
    revoke_sessions_with_prefix("")
}

/// Revoke only sessions owned by one runtime-private namespace.
pub fn revoke_sessions_with_prefix(prefix: &str) -> usize {
    let mut sessions: HashSet<String> = activity()
        .lock()
        .unwrap()
        .keys()
        .filter(|session| session.starts_with(prefix))
        .cloned()
        .collect();
    sessions.extend(
        idle_ended_sessions()
            .lock()
            .unwrap()
            .iter()
            .filter(|session| session.starts_with(prefix))
            .cloned(),
    );
    for session in &sessions {
        end_session(session);
    }
    sessions.len()
}

/// Forget terminal tombstones owned by a runtime generation that is itself
/// being destroyed. Live runtimes must retain tombstones until an explicit
/// `start_session` revival; otherwise an operator revocation could be bypassed
/// by reusing the same public session label on another transport.
pub fn forget_ended_sessions_with_prefix(prefix: &str) -> usize {
    let mut ended = ended_sessions().lock().unwrap();
    let before = ended.len();
    ended.retain(|session, _| !session.starts_with(prefix));
    let forgotten = before - ended.len();
    idle_ended_sessions()
        .lock()
        .unwrap()
        .retain(|session| !session.starts_with(prefix));
    drop(ended);
    cleanup_progress()
        .lock()
        .unwrap()
        .retain(|session, _| !session.starts_with(prefix));
    crate::capture_scope::clear_sessions_with_prefix(prefix);
    forgotten
}
