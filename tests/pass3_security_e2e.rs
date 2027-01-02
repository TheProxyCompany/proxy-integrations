use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use proxy_integrations::mcp::accounts::{
    CalendarApprovalHost, CalendarCreateEventRequest, CalendarToolSurface, MailToolSurface,
};
use proxy_integrations::mcp::messages::{MessageApprovalHost, MessagesToolSurface};
use proxy_integrations::messages::{MessagesStore, SendRequest};
use proxy_node_server::mcp_protocol::{ToolCallRequest, ToolCaller, ToolGrant};
use proxy_node_server::mcp_server::McpToolSurface;
use rusqlite::Connection;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

struct DummyMessageHost;

#[async_trait]
impl MessageApprovalHost for DummyMessageHost {
    async fn propose(
        self: Arc<Self>,
        _: SendRequest,
        _: ToolCaller,
        _: Option<String>,
        _: Option<String>,
    ) -> Result<Value, String> {
        Ok(json!({ "status": "pending_approval" }))
    }
}

#[test]
fn mail_calendar_and_messages_surfaces_enforce_symmetric_read_only_seat_grants() {
    let mail = MailToolSurface::new();
    let calendar = CalendarToolSurface::new();
    let messages = MessagesToolSurface::new(Arc::new(DummyMessageHost));

    for (name, surface) in [
        ("mail", &mail as &dyn McpToolSurface),
        ("calendar", &calendar as &dyn McpToolSurface),
        ("messages", &messages as &dyn McpToolSurface),
    ] {
        assert_eq!(
            surface.participant_grant("seat-1"),
            ToolGrant::Writer,
            "{name} must bind local participants to a writer grant so they can propose"
        );
        assert!(
            !surface.allows_unattributed_owner(),
            "{name} must refuse unattributed owner fallback"
        );
    }

    // mail_reply is dispatched but never declared as a tool, so no agent can
    // call it today. When it is declared it belongs in this writer set.
    assert!(
        !mail
            .all_tools()
            .iter()
            .any(|tool| tool.name == "mail_reply"),
        "declare mail_reply before promising it, then add it to the writer map"
    );

    for denied in [
        "mail_send",
        "mail_create_draft",
        "mail_update_draft",
        "mail_delete_draft",
    ] {
        assert!(
            !mail.grant_allows(ToolGrant::Seat, denied),
            "Seat must not call {denied}"
        );
        assert!(
            mail.grant_allows(ToolGrant::Writer, denied),
            "a writer must be able to propose {denied} through the approval host"
        );
        assert!(
            mail.grant_allows(ToolGrant::Full, denied),
            "Full must still call {denied}"
        );
    }
    for read_tool in [
        "mail_list_accounts",
        "mail_list_folders",
        "mail_search_messages",
        "mail_get_message",
    ] {
        assert!(
            mail.grant_allows(ToolGrant::Seat, read_tool),
            "Seat should read {read_tool}"
        );
    }

    assert!(!calendar.grant_allows(ToolGrant::Seat, "calendar_create_event"));
    assert!(calendar.grant_allows(ToolGrant::Writer, "calendar_create_event"));
    assert!(calendar.grant_allows(ToolGrant::Full, "calendar_create_event"));
    for read_tool in [
        "calendar_list_accounts",
        "calendar_list_calendars",
        "calendar_list_events",
        "calendar_search_events",
    ] {
        assert!(
            calendar.grant_allows(ToolGrant::Seat, read_tool),
            "Seat should read {read_tool}"
        );
    }

    assert!(!messages.grant_allows(ToolGrant::Seat, "messages_send"));
    assert!(messages.grant_allows(ToolGrant::Writer, "messages_send"));
    assert!(messages.grant_allows(ToolGrant::Full, "messages_send"));
    for read_tool in [
        "messages_check_access",
        "messages_list_chats",
        "messages_get_recent",
        "messages_search",
    ] {
        assert!(
            messages.grant_allows(ToolGrant::Seat, read_tool),
            "Seat should read {read_tool}"
        );
    }
}

type RecordedCalendarCall = (
    CalendarCreateEventRequest,
    ToolCaller,
    Option<String>,
    Option<String>,
);

struct RecordingCalendarHost {
    calls: Mutex<Vec<RecordedCalendarCall>>,
}

#[async_trait]
impl CalendarApprovalHost for RecordingCalendarHost {
    async fn propose_calendar_event(
        self: Arc<Self>,
        request: CalendarCreateEventRequest,
        caller: ToolCaller,
        agent: Option<String>,
        seat: Option<String>,
    ) -> Result<Value, String> {
        self.calls
            .lock()
            .unwrap()
            .push((request.clone(), caller, agent, seat));
        Ok(json!({
            "status": "pending_approval",
            "move_id": "calendar-create-test",
            "title": request.title,
        }))
    }
}

#[tokio::test]
async fn calendar_create_event_fails_closed_without_host_and_routes_through_approval_host() {
    let args = json!({
        "title": "Design review",
        "start": "2026-12-29T15:00:00Z",
        "end": "2026-12-29T16:00:00Z",
        "attendees": ["alex@example.com"],
    });
    let call = ToolCallRequest {
        name: "calendar_create_event".to_string(),
        arguments: Some(args),
        caller: ToolCaller::Agent,
        grant: ToolGrant::Full,
    };

    let unhosted = CalendarToolSurface::new();
    let failed = unhosted
        .handle_tool_call(&call, Some("agent-1".into()), Some("seat-1".into()))
        .await;
    assert_eq!(failed.is_error, Some(true));

    let host = Arc::new(RecordingCalendarHost {
        calls: Mutex::new(Vec::new()),
    });
    let hosted = CalendarToolSurface::with_host(Arc::clone(&host) as Arc<dyn CalendarApprovalHost>);
    let staged = hosted
        .handle_tool_call(&call, Some("agent-1".into()), Some("seat-1".into()))
        .await;
    assert_ne!(staged.is_error, Some(true));
    assert_eq!(
        staged
            .structured_content
            .as_ref()
            .and_then(|v| v.get("status"))
            .and_then(Value::as_str),
        Some("pending_approval")
    );
    let recorded = host.calls.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].0.title, "Design review");
    assert_eq!(recorded[0].1, ToolCaller::Agent);
    assert_eq!(recorded[0].2.as_deref(), Some("agent-1"));
    assert_eq!(recorded[0].3.as_deref(), Some("seat-1"));
}

#[cfg(target_os = "macos")]
#[test]
fn messages_send_rejects_hardlinks_and_enforces_review_to_send_sha256_integrity() {
    let dir = tempfile::Builder::new()
        .prefix("pass3-msg-")
        .tempdir()
        .unwrap();
    let db_path = dir.path().join("chat.db");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE handle (ROWID INTEGER PRIMARY KEY, id TEXT, service TEXT);
         CREATE TABLE chat (ROWID INTEGER PRIMARY KEY, guid TEXT, chat_identifier TEXT, display_name TEXT, service_name TEXT, room_name TEXT);
         CREATE TABLE chat_handle_join (chat_id INTEGER, handle_id INTEGER);
         CREATE TABLE message (ROWID INTEGER PRIMARY KEY, guid TEXT, text TEXT, subject TEXT, handle_id INTEGER, is_from_me INTEGER, is_sent INTEGER DEFAULT 1, error INTEGER DEFAULT 0, date INTEGER, service TEXT, associated_message_guid TEXT, associated_message_type INTEGER, associated_message_emoji TEXT, reply_to_guid TEXT, attributedBody BLOB, cache_has_attachments INTEGER DEFAULT 0);
         CREATE TABLE chat_message_join (chat_id INTEGER, message_id INTEGER);
         CREATE TABLE attachment (ROWID INTEGER PRIMARY KEY, filename TEXT, mime_type TEXT, uti TEXT, total_bytes INTEGER, transfer_name TEXT, transfer_state INTEGER DEFAULT 5);
         CREATE TABLE message_attachment_join (message_id INTEGER, attachment_id INTEGER);
         INSERT INTO handle VALUES (1, '+15550001111', 'iMessage');
         INSERT INTO chat VALUES (1, 'iMessage;-;+15550001111', '+15550001111', 'Alex', 'iMessage', NULL);
         INSERT INTO chat_handle_join VALUES (1, 1);",
    )
    .unwrap();
    drop(conn);

    let png_a = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR-REVIEWED-ORIGINAL-BYTES";
    let png_b = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR-ATTACKER-SWAPPED-PAYLOAD";
    let sha_a = hex::encode(Sha256::digest(png_a));

    let work_dir = dir.path().join("attachments");
    std::fs::create_dir_all(&work_dir).unwrap();
    let original = work_dir.join("receipt.png");
    std::fs::write(&original, png_a).unwrap();

    // 1. Hardlinked source is rejected with plain actionable guidance.
    let alias = work_dir.join("hardlink.png");
    std::fs::hard_link(&original, &alias).unwrap();
    let store = MessagesStore::new(&db_path);
    let hardlink_err = store
        .prepare_send(
            SendRequest {
                recipient: "+15550001111".into(),
                text: Some("See attached".into()),
                attachment_path: Some(alias.clone()),
            },
            |_, _, _| Ok("unused".into()),
        )
        .unwrap_err()
        .to_string();
    assert!(
        hardlink_err
            .contains("cannot be a hardlinked file; copy it to a standalone file and retry"),
        "unexpected hardlink error: {hardlink_err}"
    );
    std::fs::remove_file(&alias).unwrap();

    // 2. Prepare send, snapshot reviewed bytes, then overwrite the source file on disk.
    let snapshot = dir.path().join("reviewed-snapshot.png");
    let reviewed = store
        .prepare_send(
            SendRequest {
                recipient: "+15550001111".into(),
                text: Some("See attached".into()),
                attachment_path: Some(original.clone()),
            },
            |_, _, bytes| {
                assert_eq!(hex::encode(Sha256::digest(bytes)), sha_a);
                std::fs::write(&snapshot, bytes)?;
                Ok(format!("proxy://content/{sha_a}.png"))
            },
        )
        .unwrap();
    std::fs::write(&original, png_b).unwrap();

    let delivered_bytes: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let delivered_clone = Arc::clone(&delivered_bytes);
    let db_for_runner = db_path.clone();
    let receipt = store
        .deliver_reviewed_with(&reviewed, Some((&snapshot, &sha_a)), move |script, arg, _| {
            if script.contains("POSIX file") {
                let staged_bytes = std::fs::read(arg).map_err(|e| e.to_string())?;
                *delivered_clone.lock().unwrap() = staged_bytes;
                let conn = Connection::open(&db_for_runner).map_err(|e| e.to_string())?;
                conn.execute(
                    "INSERT OR IGNORE INTO message (ROWID, guid, text, handle_id, is_from_me, date, service, cache_has_attachments)
                     VALUES (11, 'msg-11', '', 1, 1, 900000000000000001, 'iMessage', 1)",
                    [],
                )
                .map_err(|e| e.to_string())?;
                conn.execute("INSERT OR IGNORE INTO chat_message_join VALUES (1, 11)", [])
                    .map_err(|e| e.to_string())?;
                conn.execute(
                    "INSERT OR IGNORE INTO attachment (ROWID, filename, mime_type, uti, total_bytes, transfer_name)
                     VALUES (1, '~/Library/Messages/Attachments/00/receipt.png', 'image/png', 'public.png', ?1, 'receipt.png')",
                    [png_a.len() as i64],
                )
                .map_err(|e| e.to_string())?;
                conn.execute("INSERT OR IGNORE INTO message_attachment_join VALUES (11, 1)", [])
                    .map_err(|e| e.to_string())?;
            } else {
                let conn = Connection::open(&db_for_runner).map_err(|e| e.to_string())?;
                conn.execute(
                    "INSERT OR IGNORE INTO message (ROWID, guid, text, handle_id, is_from_me, date, service, cache_has_attachments)
                     VALUES (10, 'msg-10', 'See attached', 1, 1, 900000000000000000, 'iMessage', 0)",
                    [],
                )
                .map_err(|e| e.to_string())?;
                conn.execute("INSERT OR IGNORE INTO chat_message_join VALUES (1, 10)", [])
                    .map_err(|e| e.to_string())?;
            }
            Ok(())
        })
        .unwrap();
    assert!(
        receipt.success,
        "expected confirmed send receipt: {receipt:?}"
    );
    assert_eq!(
        receipt.attachment.as_ref().unwrap().size_bytes,
        png_a.len() as u64
    );
    assert_eq!(*delivered_bytes.lock().unwrap(), png_a);

    // 3. Tampering with the snapshot on disk aborts before invoking the runner.
    std::fs::write(&snapshot, png_b).unwrap();
    let runner_called = Arc::new(Mutex::new(false));
    let runner_called_clone = Arc::clone(&runner_called);
    let tamper_err = store
        .deliver_reviewed_with(&reviewed, Some((&snapshot, &sha_a)), move |_, _, _| {
            *runner_called_clone.lock().unwrap() = true;
            Ok(())
        })
        .unwrap_err()
        .to_string();
    assert!(
        tamper_err.contains("Attachment differs from the reviewed copy"),
        "unexpected tamper error: {tamper_err}"
    );
    assert!(
        !*runner_called.lock().unwrap(),
        "runner must not run on digest mismatch"
    );
}

/// The node server composes the grant as min(tunnel, participant, requested).
/// A local party seat arrives with no tunnel principal, so it lands on Writer and
/// may propose a Move-gated write. A guest arrives through the tunnel, which caps
/// it at Seat or Nothing, so the same tool stays out of reach.
#[test]
fn a_local_writer_seat_reaches_the_move_gated_write_tools_and_a_guest_cannot() {
    let mail = MailToolSurface::new();
    let calendar = CalendarToolSurface::new();
    let messages = MessagesToolSurface::new(Arc::new(DummyMessageHost));

    for (name, surface) in [
        ("mail", &mail as &dyn McpToolSurface),
        ("calendar", &calendar as &dyn McpToolSurface),
        ("messages", &messages as &dyn McpToolSurface),
    ] {
        let participant = surface.participant_grant("participant-1");

        // Local seat: loopback, no tunnel principal, writer policy header.
        let local = ToolGrant::Full
            .narrowed_to(participant)
            .narrowed_to(ToolGrant::Writer);
        // Remote guest: the tunnel caps the same participant at Seat.
        let guest = ToolGrant::Seat
            .narrowed_to(participant)
            .narrowed_to(ToolGrant::Writer);
        // Remote party seat: party scope denies everything.
        let party_guest = ToolGrant::Nothing
            .narrowed_to(participant)
            .narrowed_to(ToolGrant::Writer);

        assert_eq!(
            local,
            ToolGrant::Writer,
            "{name}: a local seat must land on the writer grant"
        );
        assert_eq!(
            guest,
            ToolGrant::Seat,
            "{name}: a guest must stay capped at the seat grant"
        );
        assert_eq!(
            party_guest,
            ToolGrant::Nothing,
            "{name}: a party guest must stay denied"
        );

        for write_tool in write_tools(name) {
            assert!(
                surface.grant_allows(local, write_tool),
                "{name}: a local writer must reach the Move-gated {write_tool}"
            );
            assert!(
                !surface.grant_allows(guest, write_tool),
                "{name}: a guest must not reach {write_tool}"
            );
            assert!(
                !surface.grant_allows(party_guest, write_tool),
                "{name}: a party guest must not reach {write_tool}"
            );
        }
    }
}

fn write_tools(surface: &str) -> &'static [&'static str] {
    match surface {
        "mail" => &[
            "mail_send",
            "mail_create_draft",
            "mail_update_draft",
            "mail_delete_draft",
        ],
        "calendar" => &["calendar_create_event"],
        "messages" => &["messages_send"],
        other => panic!("unknown surface {other}"),
    }
}

#[tokio::test]
async fn mail_get_message_accepts_message_id_alias() {
    let mail = MailToolSurface::new();
    let call = ToolCallRequest {
        name: "mail_get_message".to_string(),
        arguments: Some(json!({
            "message_id": "msg-alias-check",
            "provider": "proxy.ing"
        })),
        caller: ToolCaller::Agent,
        grant: ToolGrant::Seat,
    };
    let res = mail
        .handle_tool_call(&call, Some("agent-1".into()), Some("seat-1".into()))
        .await;
    let text = serde_json::to_string(&res.content).unwrap_or_default();
    assert!(
        !text.contains("Missing required 'id' parameter"),
        "message_id alias must resolve instead of failing missing id: {text}"
    );
    assert!(
        text.contains("msg-alias-check"),
        "resolved message_id must reach mailbox lookup: {text}"
    );
    let schema = mail
        .all_tools()
        .into_iter()
        .find(|t| t.name == "mail_get_message")
        .expect("mail_get_message defined")
        .input_schema;
    assert!(
        schema["properties"]["message_id"].is_object(),
        "mail_get_message schema must advertise message_id alias: {schema}"
    );
}
