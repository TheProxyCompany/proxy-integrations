use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};

#[derive(Default)]
struct ProbeObserver {
    starts: Mutex<Vec<(String, SessionStartObservation)>>,
    ends: Mutex<Vec<(String, SessionEndReason, Option<CursorOutcomeObservation>)>>,
}

impl SessionObserver for ProbeObserver {
    fn on_session_started(&self, id: &str, observation: SessionStartObservation) {
        self.starts
            .lock()
            .unwrap()
            .push((id.to_owned(), observation));
    }
    fn on_tool_completed(
        &self,
        _: &str,
        _: SessionTransport,
        _: bool,
        _: Option<CaptureModality>,
        _: Option<EscalationReason>,
        _: &crate::server::ToolCompletionObservation,
    ) {
    }
    fn on_session_ended(
        &self,
        id: &str,
        reason: SessionEndReason,
        cursor: Option<CursorOutcomeObservation>,
    ) {
        self.ends
            .lock()
            .unwrap()
            .push((id.to_owned(), reason, cursor));
    }
}

fn probe_observer() -> Arc<ProbeObserver> {
    static PROBE: OnceLock<Arc<ProbeObserver>> = OnceLock::new();
    PROBE
        .get_or_init(|| {
            let probe = Arc::new(ProbeObserver::default());
            let _ = set_session_observer(probe.clone());
            probe
        })
        .clone()
}

#[test]
fn browser_mutations_are_computer_actions_but_reads_and_prepare_are_not() {
    let args = serde_json::json!({"session": "test-session"});
    for tool_name in [
        "browser_navigate",
        "browser_click",
        "browser_type",
        "browser_set_input_files",
        "browser_download",
        "browser_pointer",
    ] {
        let operation = crate::server::tool_operation(tool_name, Some(&args));
        assert!(
            crate::server::is_computer_action(tool_name, operation),
            "tool={tool_name}"
        );
    }
    for tool_name in ["get_browser_state", "browser_prepare"] {
        let operation = crate::server::tool_operation(tool_name, Some(&args));
        assert!(
            !crate::server::is_computer_action(tool_name, operation),
            "tool={tool_name}"
        );
    }
    for action in ["accept", "dismiss"] {
        let args = serde_json::json!({"action": action});
        let operation = crate::server::tool_operation("browser_dialog", Some(&args));
        assert!(crate::server::is_computer_action(
            "browser_dialog",
            operation
        ));
    }
    let inspect = serde_json::json!({"action": "inspect"});
    let operation = crate::server::tool_operation("browser_dialog", Some(&inspect));
    assert!(!crate::server::is_computer_action(
        "browser_dialog",
        operation
    ));
}

#[test]
fn fire_session_end_is_idempotent_per_id() {
    // Distinct, test-local ids so we don't collide with other tests that
    // share the process-global ENDED_SESSIONS set.
    let sid = "test-dedupe-session-AABBCC";
    let calls = Arc::new(AtomicUsize::new(0));
    let calls2 = calls.clone();
    let want = sid.to_owned();
    register_session_end_hook(move |got| {
        if got == want {
            calls2.fetch_add(1, Ordering::Relaxed);
        }
    });

    assert!(!is_session_ended(sid));
    fire_session_end(sid);
    assert!(is_session_ended(sid));
    // Second + third fire for the same id must be no-ops.
    fire_session_end(sid);
    fire_session_end(sid);
    assert_eq!(
        calls.load(Ordering::Relaxed),
        1,
        "hook must run exactly once for a given session id"
    );
}

#[test]
fn touch_then_evict_by_ttl() {
    let sid = "test-ttl-session-DDEEFF";
    touch_session(sid);
    // A huge TTL leaves it alone (just touched).
    assert!(evict_idle_with_prefix(Duration::from_secs(3600), sid)
        .iter()
        .all(|s| s != sid));
    // A zero TTL treats any prior activity as idle → evicts it.
    let evicted = evict_idle_with_prefix(Duration::ZERO, sid);
    assert!(
        evicted.iter().any(|s| s == sid),
        "zero-TTL must evict a touched session"
    );
    assert!(is_session_ended(sid), "evicted session is ended");
}

#[test]
fn anonymous_ids_are_never_tracked() {
    touch_session("default");
    touch_session("");
    // Neither shows up under a zero-TTL sweep (they were never inserted).
    let evicted = evict_idle_with_prefix(Duration::ZERO, "test-anonymous-never-matches");
    assert!(!evicted.iter().any(|s| s == "default" || s.is_empty()));
}

#[test]
fn cursor_outcomes_are_fixed_categories_without_raw_values() {
    let custom = bounded_cursor_outcome(true, true, true, Some("private.customer.theme"), true, 7);
    assert_eq!(custom.theme, CursorThemeCategory::Custom);
    assert!(custom.motion_customized);
    assert_eq!(custom.active_cursor_count, 7);
    let debug = format!("{custom:?}");
    let forbidden = "private.customer.theme";
    assert!(
        !debug.contains(forbidden),
        "cursor outcome leaked {forbidden}: {debug}"
    );

    let unknown = bounded_cursor_outcome(false, true, true, Some("cua.default"), true, 0);
    assert_eq!(unknown.theme, CursorThemeCategory::Unknown);
    assert!(!unknown.enabled);
    assert!(!unknown.visible);
    assert!(!unknown.motion_customized);
}

#[test]
fn end_session_is_explicit_teardown() {
    let sid = "test-end-session-112233";
    touch_session(sid);
    end_session(sid);
    assert!(is_session_ended(sid));
    // Its TTL entry is gone, so a later sweep doesn't re-fire for it.
    assert!(!evict_idle_with_prefix(Duration::ZERO, sid)
        .iter()
        .any(|s| s == sid));
}

#[test]
fn lifecycle_identity_is_scoped_to_its_transport_owner() {
    let sid = "test-owner-scope-session-A1B2C3";
    let owner_a = "test-owner-transport-a";
    let owner_b = "test-owner-transport-b";
    assert!(activate_session(
        sid,
        Some("shared-public-label"),
        owner_a,
        false,
        SessionTransport::McpHttp,
        SessionClientKind::Mcp,
    )
    .is_ok());

    assert!(session_snapshot(sid, owner_a, DEFAULT_SESSION_IDLE_TTL).is_some());
    assert!(session_snapshot(sid, owner_b, DEFAULT_SESSION_IDLE_TTL).is_none());
    assert!(activate_session(
        sid,
        Some("shared-public-label"),
        owner_b,
        false,
        SessionTransport::McpHttp,
        SessionClientKind::Mcp,
    )
    .is_err());
    assert!(begin_session_dispatch(
        sid,
        Some("shared-public-label"),
        owner_b,
        false,
        SessionTransport::McpHttp,
        SessionClientKind::Mcp,
    )
    .is_err());
    assert!(!end_session_for_owner(sid, owner_b));
    assert!(!is_session_ended(sid));

    assert!(end_session_for_owner(sid, owner_a));
    assert!(is_session_ended(sid));
    assert!(revive_session_for_owner(sid, owner_b).is_err());
    assert!(is_session_ended(sid));
    assert_eq!(revive_session_for_owner(sid, owner_a), Ok(true));
}

#[test]
fn atomic_start_cannot_transfer_an_ended_label_to_another_transport() {
    let sid = "test-atomic-owner-revival-B1C2D3";
    let owner_a = "test-atomic-owner-a";
    let owner_b = "test-atomic-owner-b";
    activate_session(
        sid,
        Some("recycled-label"),
        owner_a,
        false,
        SessionTransport::McpHttp,
        SessionClientKind::Mcp,
    )
    .unwrap();
    assert!(end_session_for_owner(sid, owner_a));

    assert!(activate_or_revive_session_for_owner(
        sid,
        Some("recycled-label"),
        owner_b,
        false,
        SessionTransport::McpHttp,
        SessionClientKind::Mcp,
        None,
    )
    .is_err());
    assert!(is_session_ended(sid));

    assert_eq!(
        activate_or_revive_session_for_owner(
            sid,
            Some("recycled-label"),
            owner_a,
            false,
            SessionTransport::McpHttp,
            SessionClientKind::Mcp,
            None,
        ),
        Ok(true)
    );
    assert!(session_snapshot(sid, owner_a, DEFAULT_SESSION_IDLE_TTL).is_some());
    assert!(session_snapshot(sid, owner_b, DEFAULT_SESSION_IDLE_TTL).is_none());
    assert!(end_session_for_owner(sid, owner_a));
}

#[test]
fn foreign_revival_does_not_run_an_owners_pending_cleanup() {
    let sid = "test-owner-cleanup-scope-B2C3D4";
    let owner_a = "test-owner-cleanup-transport-a";
    let owner_b = "test-owner-cleanup-transport-b";
    let cleanup_calls = Arc::new(AtomicUsize::new(0));
    let calls_for_hook = cleanup_calls.clone();
    let _registration =
        register_scoped_fallible_session_end_hook("owner-cleanup-test", move |ended| {
            if ended != sid {
                return Ok(());
            }
            let call = calls_for_hook.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                Err("retry me".into())
            } else {
                Ok(())
            }
        });

    activate_session(
        sid,
        Some("owner-cleanup"),
        owner_a,
        false,
        SessionTransport::McpHttp,
        SessionClientKind::Mcp,
    )
    .unwrap();
    assert!(end_session_for_owner(sid, owner_a));
    assert_eq!(cleanup_calls.load(Ordering::SeqCst), 1);

    assert!(revive_session_for_owner(sid, owner_b).is_err());
    assert_eq!(
        cleanup_calls.load(Ordering::SeqCst),
        1,
        "a foreign caller must not trigger cleanup callbacks"
    );

    assert_eq!(revive_session_for_owner(sid, owner_a), Ok(true));
    assert_eq!(cleanup_calls.load(Ordering::SeqCst), 2);
}

#[test]
fn concurrent_first_dispatches_share_one_lifecycle_record() {
    let sid = "test-concurrent-first-session-D4E5F6";
    let owner = "test-concurrent-first-owner";
    let barrier = Arc::new(Barrier::new(9));
    let mut workers = Vec::new();
    for _ in 0..8 {
        let barrier = barrier.clone();
        workers.push(std::thread::spawn(move || {
            barrier.wait();
            let guard = begin_session_dispatch(
                sid,
                None,
                owner,
                true,
                SessionTransport::McpStdio,
                SessionClientKind::Mcp,
            )
            .expect("same owner may join its implicit lifecycle");
            barrier.wait();
            drop(guard);
        }));
    }
    barrier.wait();
    barrier.wait();
    assert_eq!(
        list_session_snapshots(owner, DEFAULT_SESSION_IDLE_TTL)
            .into_iter()
            .filter(|snapshot| snapshot.runtime_id == sid)
            .count(),
        1
    );
    for worker in workers {
        worker.join().unwrap();
    }
    assert!(end_session_for_owner(sid, owner));
}

#[test]
fn end_waits_for_in_flight_dispatch_and_cleanup_runs_once() {
    let sid = "test-in-flight-end-session-F7A8B9";
    let owner = "test-in-flight-end-owner";
    let cleanup_calls = Arc::new(AtomicUsize::new(0));
    let cleanup_calls_for_hook = cleanup_calls.clone();
    let _registration = register_scoped_session_end_hook(move |ended| {
        if ended == sid {
            cleanup_calls_for_hook.fetch_add(1, Ordering::SeqCst);
        }
    });
    let guard = begin_session_dispatch(
        sid,
        None,
        owner,
        true,
        SessionTransport::McpStdio,
        SessionClientKind::Mcp,
    )
    .unwrap();

    activate_session(
        sid,
        None,
        owner,
        true,
        SessionTransport::McpStdio,
        SessionClientKind::Mcp,
    )
    .expect("idempotent start must preserve the live dispatch record");

    assert!(!is_session_ending(sid));
    assert!(!end_session_for_owner(sid, "unrelated-owner"));
    assert!(!is_session_ending(sid));
    assert!(end_session_for_owner(sid, owner));
    assert!(is_session_ending(sid));
    assert_eq!(cleanup_calls.load(Ordering::SeqCst), 0);
    let snapshot = session_snapshot(sid, owner, DEFAULT_SESSION_IDLE_TTL).unwrap();
    assert!(snapshot.ending);
    assert!(!is_session_ended(sid));
    assert!(!evict_idle_with_prefix(Duration::ZERO, sid)
        .iter()
        .any(|id| id == sid));

    drop(guard);
    assert!(is_session_ended(sid));
    assert!(is_session_ending(sid));
    assert_eq!(cleanup_calls.load(Ordering::SeqCst), 1);
    assert!(end_session_for_owner(sid, owner));
    assert_eq!(cleanup_calls.load(Ordering::SeqCst), 1);
}

#[test]
fn trusted_idle_ttl_override_controls_snapshot_and_eviction() {
    let sid = "test-trusted-lifecycle-ttl-A9B0C1";
    let owner = "test-trusted-lifecycle-ttl-owner";
    activate_session_with_ttl(
        sid,
        Some("trusted-ttl"),
        owner,
        false,
        SessionTransport::Daemon,
        SessionClientKind::PythonSdk,
        Duration::from_millis(1),
    )
    .unwrap();
    let snapshot = session_snapshot(sid, owner, Duration::from_secs(3600)).unwrap();
    assert!(snapshot.expires_in <= Duration::from_millis(1));
    let operator_snapshot = list_session_snapshots_with_prefix(
        "test-trusted-lifecycle-ttl-",
        Duration::from_secs(3600),
    )
    .into_iter()
    .find(|snapshot| snapshot.runtime_id == sid)
    .unwrap();
    assert!(operator_snapshot.expires_in <= Duration::from_millis(1));

    std::thread::sleep(Duration::from_millis(5));
    assert_eq!(
        evict_idle_with_prefix(Duration::from_secs(3600), sid),
        vec![sid.to_owned()],
        "the trusted per-session TTL must override the runtime fallback"
    );
}

#[test]
fn partial_cleanup_retries_only_failed_hooks_then_allows_revival() {
    let sid = "test-partial-cleanup-retry-C8D9E0";
    let retryable_calls = Arc::new(AtomicUsize::new(0));
    let retryable_for_hook = retryable_calls.clone();
    let _retryable =
        register_scoped_fallible_session_end_hook("retryable-test-hook", move |ended| {
            if ended != sid {
                return Ok(());
            }
            let attempt = retryable_for_hook.fetch_add(1, Ordering::SeqCst);
            if attempt == 0 {
                Err("synthetic first-attempt failure".into())
            } else {
                Ok(())
            }
        });
    let successful_calls = Arc::new(AtomicUsize::new(0));
    let successful_for_hook = successful_calls.clone();
    let _successful = register_scoped_session_end_hook(move |ended| {
        if ended == sid {
            successful_for_hook.fetch_add(1, Ordering::SeqCst);
        }
    });

    touch_session(sid);
    end_session(sid);
    assert!(is_session_ended(sid));
    assert_eq!(retryable_calls.load(Ordering::SeqCst), 1);
    assert_eq!(successful_calls.load(Ordering::SeqCst), 1);

    let report = retry_session_cleanup(sid);
    assert!(report.complete);
    assert!(report.failures.is_empty());
    assert_eq!(retryable_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        successful_calls.load(Ordering::SeqCst),
        1,
        "successful cleanup hooks must not run twice"
    );
    assert!(revive_session(sid));
}

#[test]
fn only_the_owners_unnamed_session_is_recreated_after_an_idle_end() {
    let pid = std::process::id();
    let implicit = format!("idle-recreate-implicit-{pid}");
    let named = format!("idle-recreate-named-{pid}");
    let named_owner = format!("idle-recreate-named-owner-{pid}");
    let begin = |id: &str, label: Option<&str>, owner: &str| {
        begin_session_dispatch(
            id,
            label,
            owner,
            label.is_none(),
            SessionTransport::McpStdio,
            SessionClientKind::Mcp,
        )
    };
    // Fail at the idle end and at the first recreation attempt.
    let failures = Arc::new(AtomicUsize::new(2));
    let failures_for_hook = failures.clone();
    let observed = implicit.clone();
    let _hook = register_scoped_fallible_session_end_hook("idle-recreate-test", move |id| {
        if id == observed
            && failures_for_hook
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    left.checked_sub(1)
                })
                .is_ok()
        {
            return Err("synthetic cleanup failure".into());
        }
        Ok(())
    });

    drop(begin(&implicit, None, &implicit).unwrap());
    drop(begin(&named, Some("named"), &named_owner).unwrap());
    assert_eq!(
        evict_idle_with_prefix(Duration::ZERO, &implicit),
        std::slice::from_ref(&implicit)
    );
    assert_eq!(
        evict_idle_with_prefix(Duration::ZERO, &named),
        std::slice::from_ref(&named)
    );

    // A named episode keeps its resurrection guard.
    assert!(!recreates_on_next_call(&named, &named_owner));
    assert_eq!(
        begin(&named, Some("named"), &named_owner).err(),
        Some("session has ended")
    );
    // Another transport cannot claim the unnamed id.
    assert_eq!(
        begin(&implicit, None, "another-transport").err(),
        Some("session has ended")
    );
    // Unfinished cleanup is retried by the call and blocks recreation.
    assert!(recreates_on_next_call(&implicit, &implicit));
    assert_eq!(
        begin(&implicit, None, &implicit).err(),
        Some("session cleanup is incomplete; retry the call")
    );
    let guard = begin(&implicit, None, &implicit).expect("recreated after cleanup");
    assert!(!is_session_ended(&implicit));
    assert!(
        session_snapshot(&implicit, &implicit, DEFAULT_SESSION_IDLE_TTL)
            .is_some_and(|snapshot| snapshot.implicit)
    );
    drop(guard);

    // An explicit end stays terminal until start_session.
    end_session(&implicit);
    assert!(!recreates_on_next_call(&implicit, &implicit));
    assert_eq!(
        begin(&implicit, None, &implicit).err(),
        Some("session has ended")
    );
    assert!(revive_session(&implicit));
    assert!(revive_session(&named));
}

#[test]
fn revive_clears_the_tombstone_for_an_ended_id() {
    let sid = "test-revive-session-445566";
    touch_session(sid);
    end_session(sid);
    assert!(is_session_ended(sid), "ended id is tombstoned");

    // Explicit re-declare revives it: tombstone cleared, returns true.
    assert!(revive_session(sid), "revive reports the id was ended");
    assert!(!is_session_ended(sid), "revived id is live again");

    // Reviving a live (or never-ended) id is a no-op returning false.
    assert!(!revive_session(sid), "reviving a live id is a no-op");
    assert!(!revive_session("test-never-ended-778899"));
}

#[test]
fn runtime_revoke_retains_tombstones_until_revival_or_runtime_teardown() {
    let prefix = "__cua_runtime_00112233445566778899aabbccddeeff:";
    let sid = format!("{prefix}revoked-session");
    touch_session(&sid);

    assert_eq!(revoke_sessions_with_prefix(prefix), 1);
    assert!(is_session_ended(&sid));
    touch_session(&sid);
    assert!(
        !has_session_activity(&sid),
        "ordinary traffic must not resurrect a revoked runtime session"
    );

    assert!(revive_session(&sid));
    touch_session(&sid);
    assert!(has_session_activity(&sid));
    end_session(&sid);
    assert_eq!(forget_ended_sessions_with_prefix(prefix), 1);
    assert!(!is_session_ended(&sid));
}

#[test]
fn revive_is_noop_for_anonymous_ids() {
    // The anonymous fallback is never tracked, so there is nothing to revive.
    assert!(!revive_session("default"));
    assert!(!revive_session(""));
}

#[test]
fn tool_context_accepts_trusted_implicit_session_and_uses_fixed_action_classes() {
    let _ = probe_observer();
    assert!(begin_tool_call(
        "click",
        &serde_json::json!({"_session_id": "private-fallback"}),
        true,
        SessionTransport::McpStdio,
        SessionClientKind::Mcp,
    )
    .is_some());
    assert!(begin_tool_call(
        "click",
        &serde_json::json!({"session": "default"}),
        true,
        SessionTransport::McpStdio,
        SessionClientKind::Mcp,
    )
    .is_none());

    let pointer = begin_tool_call(
        "click",
        &serde_json::json!({"session": "test-action-pointer-AB12"}),
        true,
        SessionTransport::McpStdio,
        SessionClientKind::Mcp,
    )
    .unwrap();
    assert!(pointer.computer_action);

    let page_write = begin_tool_call(
        "page",
        &serde_json::json!({
            "session": "test-action-page-write-CD34",
            "action": "insert_text",
            "text": "not retained"
        }),
        true,
        SessionTransport::McpHttp,
        SessionClientKind::Mcp,
    )
    .unwrap();
    assert!(page_write.computer_action);
    assert!(!format!("{}", page_write.computer_action).contains("not retained"));

    let page_read = begin_tool_call(
        "page",
        &serde_json::json!({
            "session": "test-action-page-read-EF56",
            "action": "query_dom",
            "selector": "private selector"
        }),
        true,
        SessionTransport::McpHttp,
        SessionClientKind::Mcp,
    )
    .unwrap();
    assert!(!page_read.computer_action);

    let state_read = begin_tool_call(
        "get_window_state",
        &serde_json::json!({"session": "test-action-read-GH78"}),
        true,
        SessionTransport::Daemon,
        SessionClientKind::Direct,
    )
    .unwrap();
    assert!(!state_read.computer_action);

    let escalation = begin_tool_call(
        "escalate_session",
        &serde_json::json!({
            "session": "test-action-escalate-IJ90",
            "reason": "no_window_target",
            "detail": "private free-form detail is not observed"
        }),
        true,
        SessionTransport::Daemon,
        SessionClientKind::TypescriptSdk,
    )
    .unwrap();
    assert_eq!(
        escalation.escalation_reason,
        Some(EscalationReason::NoWindowTarget)
    );

    assert_eq!(
        capture_modality_for(
            "click",
            &serde_json::json!({
                "target": {"kind": "window", "pid": 7, "window_id": 9}
            }),
        ),
        Some(CaptureModality::Window)
    );
    assert_eq!(
        capture_modality_for(
            "click",
            &serde_json::json!({
                "target": {"kind": "desktop", "display_id": "primary"}
            }),
        ),
        Some(CaptureModality::Desktop)
    );
}

#[test]
fn observer_distinguishes_explicit_idle_revival_and_control_cleanup() {
    let probe = probe_observer();
    let _ = set_cursor_outcome_reader(Arc::new(|_| {
        bounded_cursor_outcome(true, true, true, Some("cua.default"), false, 2)
    }));
    let explicit = "test-observer-explicit-IJ90";
    begin_tool_call(
        "start_session",
        &serde_json::json!({"session": explicit, "capture_scope": "desktop"}),
        true,
        SessionTransport::McpStdio,
        SessionClientKind::Mcp,
    )
    .unwrap();
    end_session(explicit);

    let idle = "test-observer-idle-KL12";
    begin_tool_call(
        "click",
        &serde_json::json!({"session": idle}),
        true,
        SessionTransport::McpHttp,
        SessionClientKind::Mcp,
    )
    .unwrap();
    end_session_with_reason(idle, SessionEndReason::IdleTimeout);

    let revived = "test-observer-revived-MN34";
    touch_session(revived);
    end_session(revived);
    begin_tool_call(
        "start_session",
        &serde_json::json!({"session": revived}),
        true,
        SessionTransport::Daemon,
        SessionClientKind::PythonSdk,
    )
    .unwrap();

    let control = "test-observer-control-OP56";
    begin_tool_call(
        "click",
        &serde_json::json!({"session": control}),
        true,
        SessionTransport::McpStdio,
        SessionClientKind::Mcp,
    )
    .unwrap();
    fire_session_end(control);

    let runtime_owned = "test-observer-runtime-owned-QR78";
    begin_tool_call_with_state(
        "click",
        &serde_json::json!({"session": runtime_owned}),
        true,
        SessionTransport::Daemon,
        SessionClientKind::Direct,
        Some(SessionObservationState {
            ended: false,
            capture_scope: CaptureScope::Window,
        }),
    )
    .unwrap();

    let starts = probe.starts.lock().unwrap();
    assert!(starts.iter().any(|(id, observation)| {
        id == explicit
            && observation.declaration == SessionDeclaration::StartSession
            && !observation.revived
            && observation.client_kind == SessionClientKind::Mcp
            && observation.capture_scope == CaptureScope::Desktop
    }));
    assert!(starts.iter().any(|(id, observation)| {
        id == idle
            && observation.declaration == SessionDeclaration::ImplicitFirstAction
            && observation.transport == SessionTransport::McpHttp
    }));
    assert!(starts
        .iter()
        .any(|(id, observation)| id == revived && observation.revived));
    assert!(starts.iter().any(|(id, observation)| {
        id == runtime_owned
            && observation.declaration == SessionDeclaration::ImplicitFirstAction
            && observation.capture_scope == CaptureScope::Window
    }));
    drop(starts);

    let ends = probe.ends.lock().unwrap();
    assert!(ends.iter().any(|(id, reason, cursor)| {
        id == explicit
            && *reason == SessionEndReason::Explicit
            && cursor.is_some_and(|value| {
                value.theme == CursorThemeCategory::Default && value.active_cursor_count == 2
            })
    }));
    assert!(ends
        .iter()
        .any(|(id, reason, _)| { id == idle && *reason == SessionEndReason::IdleTimeout }));
    assert!(!ends.iter().any(|(id, _, _)| id == control));
}

/// cua-spacesd's `/mcp` ends a run by its public transport id, while the
/// registry keyed the run's sessions (and cursors) by the runtime-private
/// id. The end must reach those keys, including labelled sessions the
/// run owns, and must not touch another run.
#[test]
fn trusted_adapter_transport_end_reaches_runtime_scoped_sessions() {
    let registry = crate::session_authorization::configured_registry().unwrap();
    let transport = "agent-test-trusted-end-7f3a";
    let other = "agent-test-trusted-end-other-7f3a";
    let scoped = registry.runtime_session_key(transport);
    let labelled = registry.runtime_session_key("test-trusted-end-label-7f3a");
    let other_scoped = registry.runtime_session_key(other);
    let ended = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = ended.clone();
    let _hook = register_scoped_session_end_hook(move |id| {
        seen.lock().unwrap().push(id.to_owned());
    });
    for (id, label, owner) in [
        (&scoped, None, &scoped),
        (&labelled, Some("test-trusted-end-label-7f3a"), &scoped),
        (&other_scoped, None, &other_scoped),
    ] {
        drop(
            begin_session_dispatch(
                id,
                label,
                owner,
                label.is_none(),
                SessionTransport::McpHttp,
                SessionClientKind::Mcp,
            )
            .unwrap(),
        );
    }

    assert_eq!(end_trusted_adapter_transport(transport), 2);
    let ended = ended.lock().unwrap().clone();
    assert!(ended.contains(&scoped), "{ended:?}");
    assert!(ended.contains(&labelled), "{ended:?}");
    assert!(!ended.contains(&other_scoped), "{ended:?}");
    assert!(is_session_ended(&scoped) && is_session_ended(&labelled));
    assert!(!is_session_ended(&other_scoped));
    assert!(!is_session_ended(transport), "the bare id is not a session");

    // A transport that never owned a session ends nothing.
    assert_eq!(
        end_trusted_adapter_transport("agent-test-never-seen-7f3a"),
        0
    );
    assert_eq!(end_trusted_adapter_transport("default"), 0);
    end_session(&other_scoped);
}
