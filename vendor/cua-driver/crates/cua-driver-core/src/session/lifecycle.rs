use super::{
    activity, end_session, end_session_with_reason, ended_sessions, finish_session_end,
    fire_session_revive_for_owner, idle_ended_sessions, is_trackable, lifecycle_records,
    recreates_on_next_call, retry_session_cleanup, session_idle_duration, LifecycleRecord,
    SessionClientKind, SessionEndReason, SessionTransport,
};
use std::collections::HashSet;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct LifecycleSessionSnapshot {
    pub runtime_id: String,
    pub public_label: Option<String>,
    pub implicit: bool,
    pub transport: SessionTransport,
    pub client_kind: SessionClientKind,
    pub owner_transport: String,
    pub ending: bool,
    pub started_for: Duration,
    pub idle: Duration,
    pub idle_ttl: Duration,
    pub expires_in: Duration,
}

/// RAII protection for one admitted session-requiring dispatch. Idle eviction
/// cannot end the session while this guard is alive. Dropping it refreshes the
/// idle clock at platform-dispatch completion and completes any end that raced
/// the call.
pub struct SessionDispatchGuard {
    session_id: String,
}

impl Drop for SessionDispatchGuard {
    fn drop(&mut self) {
        let pending = {
            let mut records = lifecycle_records().lock().unwrap();
            let Some(record) = records.get_mut(&self.session_id) else {
                return;
            };
            record.in_flight = record.in_flight.saturating_sub(1);
            activity()
                .lock()
                .unwrap()
                .insert(self.session_id.clone(), Instant::now());
            (record.in_flight == 0)
                .then(|| record.pending_end.take())
                .flatten()
        };
        if let Some(reason) = pending {
            finish_session_end(&self.session_id, reason);
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn begin_session_dispatch(
    session_id: &str,
    public_label: Option<&str>,
    owner_transport: &str,
    implicit: bool,
    transport: SessionTransport,
    client_kind: SessionClientKind,
) -> Result<SessionDispatchGuard, &'static str> {
    begin_session_dispatch_inner(
        session_id,
        public_label,
        owner_transport,
        implicit,
        transport,
        client_kind,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn begin_session_dispatch_with_ttl(
    session_id: &str,
    public_label: Option<&str>,
    owner_transport: &str,
    implicit: bool,
    transport: SessionTransport,
    client_kind: SessionClientKind,
    idle_ttl: Duration,
) -> Result<SessionDispatchGuard, &'static str> {
    begin_session_dispatch_inner(
        session_id,
        public_label,
        owner_transport,
        implicit,
        transport,
        client_kind,
        Some(idle_ttl),
    )
}

#[allow(clippy::too_many_arguments)]
fn begin_session_dispatch_inner(
    session_id: &str,
    public_label: Option<&str>,
    owner_transport: &str,
    implicit: bool,
    transport: SessionTransport,
    client_kind: SessionClientKind,
    idle_ttl: Option<Duration>,
) -> Result<SessionDispatchGuard, &'static str> {
    if !is_trackable(session_id) {
        return Err("session has ended");
    }
    // An unnamed transport session reclaimed by the idle sweep starts a new
    // lifecycle episode on its owner's next call instead of refusing every
    // later call. Its cleanup must have finished first, so snapshots, element
    // tokens, grants, and recordings from the ended episode stay retired.
    let recreate = recreates_on_next_call(session_id, owner_transport);
    if recreate && !retry_session_cleanup(session_id).complete {
        return Err("session cleanup is incomplete; retry the call");
    }
    let now = Instant::now();
    let recreated = {
        // Keep tombstone admission and live-record insertion in one critical
        // section. Otherwise an end could land between the old pre-check and
        // insertion, leaving a tombstoned record that was silently recreated
        // by a racing first action.
        let mut ended = ended_sessions().lock().unwrap();
        let mut idle_ended = idle_ended_sessions().lock().unwrap();
        let recreated = ended.contains_key(session_id);
        if recreated
            && !(recreate
                && idle_ended.contains(session_id)
                && ended
                    .get(session_id)
                    .is_some_and(|owner| owner.as_deref() == Some(owner_transport)))
        {
            return Err("session has ended");
        }
        let mut records = lifecycle_records().lock().unwrap();
        let record = records
            .entry(session_id.to_owned())
            .or_insert_with(|| LifecycleRecord {
                public_label: public_label.map(str::to_owned),
                implicit,
                owner_transport: owner_transport.to_owned(),
                transport,
                client_kind,
                started_at: now,
                idle_ttl,
                in_flight: 0,
                pending_end: None,
            });
        if record.owner_transport != owner_transport {
            return Err("session is not available to this transport");
        }
        if record.pending_end.is_some() {
            return Err("session is ending");
        }
        if idle_ttl.is_some() {
            record.idle_ttl = idle_ttl;
        }
        record.in_flight += 1;
        if recreated {
            ended.remove(session_id);
            idle_ended.remove(session_id);
        }
        recreated
    };
    activity()
        .lock()
        .unwrap()
        .insert(session_id.to_owned(), now);
    if recreated {
        // Platform overlays keep their own late-command tombstones; clear
        // them exactly as an explicit start_session revival would.
        fire_session_revive_for_owner(session_id, owner_transport);
    }
    Ok(SessionDispatchGuard {
        session_id: session_id.to_owned(),
    })
}

#[allow(clippy::too_many_arguments)]
pub fn activate_session(
    session_id: &str,
    public_label: Option<&str>,
    owner_transport: &str,
    implicit: bool,
    transport: SessionTransport,
    client_kind: SessionClientKind,
) -> Result<(), &'static str> {
    activate_session_inner(
        session_id,
        public_label,
        owner_transport,
        implicit,
        transport,
        client_kind,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn activate_session_with_ttl(
    session_id: &str,
    public_label: Option<&str>,
    owner_transport: &str,
    implicit: bool,
    transport: SessionTransport,
    client_kind: SessionClientKind,
    idle_ttl: Duration,
) -> Result<(), &'static str> {
    activate_session_inner(
        session_id,
        public_label,
        owner_transport,
        implicit,
        transport,
        client_kind,
        Some(idle_ttl),
    )
}

#[allow(clippy::too_many_arguments)]
fn activate_session_inner(
    session_id: &str,
    public_label: Option<&str>,
    owner_transport: &str,
    implicit: bool,
    transport: SessionTransport,
    client_kind: SessionClientKind,
    idle_ttl: Option<Duration>,
) -> Result<(), &'static str> {
    let now = Instant::now();
    {
        let mut records = lifecycle_records().lock().unwrap();
        if let Some(record) = records.get_mut(session_id) {
            if record.owner_transport != owner_transport {
                return Err("session is not available to this transport");
            }
            if record.pending_end.is_some() {
                return Err("session is ending");
            }
            if idle_ttl.is_some() {
                record.idle_ttl = idle_ttl;
            }
        } else {
            records.insert(
                session_id.to_owned(),
                LifecycleRecord {
                    public_label: public_label.map(str::to_owned),
                    implicit,
                    owner_transport: owner_transport.to_owned(),
                    transport,
                    client_kind,
                    started_at: now,
                    idle_ttl,
                    in_flight: 0,
                    pending_end: None,
                },
            );
        }
    }
    activity()
        .lock()
        .unwrap()
        .insert(session_id.to_owned(), now);
    Ok(())
}

/// Atomically declare a lifecycle episode for one authenticated transport.
///
/// Unlike calling `revive_session_for_owner` and `activate_session` in two
/// steps, this does not leave a gap where another transport can claim a
/// recycled public label after its tombstone is cleared. Cleanup is completed
/// before the transition, then the tombstone removal and live owner binding
/// happen under one lock order.
#[allow(clippy::too_many_arguments)]
pub fn activate_or_revive_session_for_owner(
    session_id: &str,
    public_label: Option<&str>,
    owner_transport: &str,
    implicit: bool,
    transport: SessionTransport,
    client_kind: SessionClientKind,
    idle_ttl: Option<Duration>,
) -> Result<bool, &'static str> {
    if !is_trackable(session_id) {
        return Err("session is not available to this transport");
    }

    let needs_cleanup = {
        let ended = ended_sessions().lock().unwrap();
        match ended.get(session_id) {
            Some(Some(owner)) if owner != owner_transport => {
                return Err("session is not available to this transport");
            }
            Some(None) if owner_transport != session_id => {
                return Err("session is not available to this transport");
            }
            Some(_) => true,
            None => false,
        }
    };
    if needs_cleanup && !retry_session_cleanup(session_id).complete {
        return Err("session cleanup is incomplete; retry end_session before revival");
    }

    let now = Instant::now();
    let revived = {
        let mut ended = ended_sessions().lock().unwrap();
        let revived = match ended.get(session_id) {
            Some(Some(owner)) if owner != owner_transport => {
                return Err("session is not available to this transport");
            }
            Some(None) if owner_transport != session_id => {
                return Err("session is not available to this transport");
            }
            Some(_) => true,
            None => false,
        };

        let mut records = lifecycle_records().lock().unwrap();
        if let Some(record) = records.get_mut(session_id) {
            if record.owner_transport != owner_transport || record.pending_end.is_some() {
                return Err("session is not available to this transport");
            }
            if idle_ttl.is_some() {
                record.idle_ttl = idle_ttl;
            }
        } else {
            records.insert(
                session_id.to_owned(),
                LifecycleRecord {
                    public_label: public_label.map(str::to_owned),
                    implicit,
                    owner_transport: owner_transport.to_owned(),
                    transport,
                    client_kind,
                    started_at: now,
                    idle_ttl,
                    in_flight: 0,
                    pending_end: None,
                },
            );
        }
        if revived {
            ended.remove(session_id);
            idle_ended_sessions().lock().unwrap().remove(session_id);
        }
        revived
    };
    activity()
        .lock()
        .unwrap()
        .insert(session_id.to_owned(), now);
    Ok(revived)
}

pub fn session_snapshot(
    session_id: &str,
    owner_transport: &str,
    ttl: Duration,
) -> Option<LifecycleSessionSnapshot> {
    let record = lifecycle_records().lock().unwrap().get(session_id)?.clone();
    if record.owner_transport != owner_transport {
        return None;
    }
    let idle = session_idle_duration(session_id).unwrap_or_default();
    let ttl = record.idle_ttl.unwrap_or(ttl);
    Some(LifecycleSessionSnapshot {
        runtime_id: session_id.to_owned(),
        public_label: record.public_label.clone(),
        implicit: record.implicit,
        transport: record.transport,
        client_kind: record.client_kind,
        owner_transport: record.owner_transport.clone(),
        ending: record.pending_end.is_some(),
        started_for: record.started_at.elapsed(),
        idle,
        idle_ttl: ttl,
        expires_in: ttl.saturating_sub(idle),
    })
}

fn session_owner_matches(session_id: &str, owner_transport: &str) -> bool {
    if lifecycle_records()
        .lock()
        .unwrap()
        .get(session_id)
        .is_some_and(|record| record.owner_transport == owner_transport)
    {
        return true;
    }
    ended_sessions()
        .lock()
        .unwrap()
        .get(session_id)
        .is_some_and(|owner| owner.as_deref() == Some(owner_transport))
}

/// End a lifecycle episode only when it belongs to the authenticated
/// transport. Returns `false` for unknown and foreign ids alike so callers can
/// provide one non-enumerating response.
pub fn end_session_for_owner(session_id: &str, owner_transport: &str) -> bool {
    if !session_owner_matches(session_id, owner_transport) {
        return false;
    }
    end_session(session_id);
    true
}

/// End every driver session a trusted transport adapter's session owns,
/// keyed the way [`crate::tool::ToolRegistry::invoke_from_trusted_adapter`]
/// keys them.
///
/// An in-process host (cua-spacesd's `/mcp`) names its transport sessions
/// with public ids such as `agent-<run>` or an `Mcp-Session-Id`, but registry
/// dispatch keys every session it owns, and so every agent cursor, by the
/// runtime-private `__cua_runtime_<generation>:<id>`. Ending the bare id would
/// fire the cleanup hooks for a key no cursor uses, leaving the overlay drawn
/// until it idled out. Returns how many sessions ended; a transport that never
/// dispatched a session-owning call ends nothing and leaves no tombstone.
pub fn end_trusted_adapter_transport(transport_session: &str) -> usize {
    if !is_trackable(transport_session) {
        return 0;
    }
    let Ok(registry) = crate::session_authorization::configured_registry() else {
        return 0;
    };
    end_sessions_for_owner(
        &registry.runtime_session_key(transport_session),
        SessionEndReason::Explicit,
    )
}

pub fn list_session_snapshots(
    owner_transport: &str,
    ttl: Duration,
) -> Vec<LifecycleSessionSnapshot> {
    let mut ids = lifecycle_records()
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, record)| record.owner_transport == owner_transport)
        .map(|(id, record)| (record.started_at, id.clone()))
        .collect::<Vec<_>>();
    ids.sort_by_key(|(started, id)| (*started, id.clone()));
    ids.into_iter()
        .filter_map(|(_, id)| session_snapshot(&id, owner_transport, ttl))
        .collect()
}

/// Trusted local-host view scoped to one runtime generation. This is not used
/// by agent tools; the operator adapter applies redaction before serialization.
pub fn list_session_snapshots_with_prefix(
    runtime_prefix: &str,
    ttl: Duration,
) -> Vec<LifecycleSessionSnapshot> {
    let mut records = lifecycle_records()
        .lock()
        .unwrap()
        .iter()
        .filter(|(id, _)| id.starts_with(runtime_prefix))
        .map(|(id, record)| (record.started_at, id.clone(), record.clone()))
        .collect::<Vec<_>>();
    records.sort_by_key(|(started, id, _)| (*started, id.clone()));
    records
        .into_iter()
        .map(|(_, runtime_id, record)| {
            let idle = session_idle_duration(&runtime_id).unwrap_or_default();
            let idle_ttl = record.idle_ttl.unwrap_or(ttl);
            LifecycleSessionSnapshot {
                runtime_id,
                public_label: record.public_label,
                implicit: record.implicit,
                transport: record.transport,
                client_kind: record.client_kind,
                owner_transport: record.owner_transport,
                ending: record.pending_end.is_some(),
                started_for: record.started_at.elapsed(),
                idle,
                idle_ttl,
                expires_in: idle_ttl.saturating_sub(idle),
            }
        })
        .collect()
}

pub fn end_sessions_for_owner(owner_transport: &str, reason: SessionEndReason) -> usize {
    let mut ids = lifecycle_records()
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, record)| record.owner_transport == owner_transport)
        .map(|(id, _)| id.clone())
        .collect::<HashSet<_>>();
    if idle_ended_sessions()
        .lock()
        .unwrap()
        .contains(owner_transport)
    {
        ids.insert(owner_transport.to_owned());
    }
    for id in &ids {
        end_session_with_reason(id, reason);
    }
    ids.len()
}
