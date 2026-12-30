use chrono::{TimeZone, Utc};

use super::*;
use crate::messages::MessageRecord;

fn text(guid: &str, sender: &str, at: DateTime<Utc>, body: &str) -> MessageRecord {
    MessageRecord {
        row_id: 1,
        guid: guid.to_string(),
        chat_guid: format!("iMessage;-;{sender}"),
        chat_identifier: Some(sender.to_string()),
        chat_display_name: None,
        is_group: false,
        sender: Some(sender.to_string()),
        sender_name: Some("Dana Reyes".to_string()),
        service: Some("iMessage".to_string()),
        is_from_me: false,
        sent_at: Some(at.to_rfc3339()),
        subject: None,
        text: body.to_string(),
        reply_to_guid: None,
        reply_to: None,
        mentions: Vec::new(),
        reaction: None,
        reactions: Vec::new(),
        attachments: Vec::new(),
    }
}

fn email(id: &str, from: &str, at: DateTime<Utc>, subject: &str) -> ProxyIngMailMessage {
    ProxyIngMailMessage {
        id: id.to_string(),
        thread_id: format!("thread-{id}"),
        mailbox: "inbox".to_string(),
        direction: "inbound".to_string(),
        address: "proxy@proxy.ing".to_string(),
        from_address: from.to_string(),
        from_name: None,
        to_addresses: vec!["proxy@proxy.ing".to_string()],
        cc_addresses: Vec::new(),
        subject: subject.to_string(),
        snippet: subject.to_string(),
        body_text: subject.to_string(),
        body_html: None,
        unread: true,
        starred: false,
        spf_verified: true,
        dkim_verified: true,
        internet_message_id: None,
        provider_message_id: None,
        authentication_results: None,
        created_at: format_timestamp(at),
        updated_at: format_timestamp(at),
    }
}

fn party(id: &str, at: DateTime<Utc>, body: &str) -> PartyMessage {
    PartyMessage {
        id: id.to_string(),
        conversation: "Lantern rebuild".to_string(),
        sent_at: at,
        sender: Some("+14155550123".to_string()),
        sender_name: Some("Dana Reyes".to_string()),
        text: body.to_string(),
    }
}

fn at(month: u32, day: u32, hour: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, month, day, hour, 0, 0).unwrap()
}

fn assembler_for(store: &crate::call_history::CallHistoryStore) -> TimelineAssembler {
    TimelineAssembler::standard(
        &ContextSource::DEFAULT_ENABLED,
        vec![
            Box::new(CallTimelineSource::new(store.clone())),
            Box::new(MessageTimelineSource::new(vec![text(
                "msg-1",
                "+14155550123",
                at(12, 22, 22),
                "landed, thanks",
            )])),
            Box::new(MailTimelineSource::new(vec![email(
                "mail-1",
                "dana@example.com",
                at(12, 22, 21),
                "Lantern statement of work",
            )])),
            Box::new(PartyTimelineSource::new(vec![party(
                "party-1",
                at(12, 23, 9),
                "shipping the call timeline now",
            )])),
        ],
    )
}

#[test]
fn calls_join_texts_emails_and_party_messages_in_one_sequence() {
    let (_dir, store) = crate::call_history::tests::fixture();
    let assembler = assembler_for(&store);
    let report = assembler.assemble(&TimelineRequest {
        limit: 50,
        ..TimelineRequest::default()
    });

    assert_eq!(report.count, 11);
    assert_eq!(
        report.sources,
        vec![
            SourceStatus { source: ContextSource::Calls, returned: 8, error: None },
            SourceStatus { source: ContextSource::Messages, returned: 1, error: None },
            SourceStatus { source: ContextSource::Mail, returned: 1, error: None },
            SourceStatus { source: ContextSource::Party, returned: 1, error: None },
        ]
    );

    // Newest first across four different stores and four shapes.
    let order = report
        .items
        .iter()
        .map(|item| (item.source, item.at_rfc3339.clone()))
        .collect::<Vec<_>>();
    assert_eq!(order[0].0, ContextSource::Party);
    assert_eq!(order[1], (ContextSource::Messages, "2026-12-22T22:00:00.000Z".to_string()));
    assert_eq!(order[2], (ContextSource::Calls, "2026-12-22T21:58:20.904Z".to_string()));
    assert_eq!(order[3], (ContextSource::Mail, "2026-12-22T21:00:00.000Z".to_string()));
    assert!(order.windows(2).all(|pair| pair[0].1 >= pair[1].1));

    let call = report
        .items
        .iter()
        .find(|item| item.source == ContextSource::Calls)
        .unwrap();
    assert_eq!(call.title, "FaceTime call to +12013125897 (40s)");
    assert_eq!(call.id, "uid-7");
    assert_eq!(call.contact.as_deref(), Some("+12013125897"));
}

#[test]
fn the_source_list_decides_what_appears() {
    let (_dir, store) = crate::call_history::tests::fixture();
    let mut assembler = assembler_for(&store);
    let all = assembler.registered();
    assert_eq!(all, ContextSource::ALL.to_vec());

    let request = TimelineRequest {
        sources: vec![ContextSource::Calls, ContextSource::Party],
        ..TimelineRequest::default()
    };
    let report = assembler.assemble(&request);
    assert!(report
        .items
        .iter()
        .all(|item| matches!(item.source, ContextSource::Calls | ContextSource::Party)));
    assert_eq!(report.sources.len(), 2);

    // Disabling a source by list, not by removing a hardcoded call.
    assembler = TimelineAssembler::standard(
        &[ContextSource::Mail],
        vec![
            Box::new(MessageTimelineSource::new(vec![text(
                "msg-1",
                "+14155550123",
                at(12, 22, 22),
                "landed, thanks",
            )])),
            Box::new(MailTimelineSource::new(vec![email(
                "mail-1",
                "dana@example.com",
                at(12, 22, 21),
                "Lantern statement of work",
            )])),
        ],
    );
    assert_eq!(assembler.registered(), vec![ContextSource::Mail]);
    let report = assembler.assemble(&TimelineRequest::default());
    assert_eq!(report.count, 1);
    assert_eq!(report.items[0].source, ContextSource::Mail);
}

#[test]
fn an_unreadable_call_store_is_reported_and_the_other_sources_still_fuse() {
    let dir = tempfile::tempdir().unwrap();
    let missing = crate::call_history::CallHistoryStore::new(dir.path().join("absent.storedata"));
    let assembler = TimelineAssembler::new(vec![
        Box::new(CallTimelineSource::new(missing)),
        Box::new(PartyTimelineSource::new(vec![party(
            "party-1",
            at(12, 23, 9),
            "shipping the call timeline now",
        )])),
    ]);
    let report = assembler.assemble(&TimelineRequest::default());
    assert_eq!(report.count, 1);
    let calls = report
        .sources
        .iter()
        .find(|status| status.source == ContextSource::Calls)
        .unwrap();
    assert_eq!(calls.returned, 0);
    assert!(calls.error.as_deref().unwrap_or_default().contains("not found"));
}

#[test]
fn a_permission_denial_reads_as_unreadable_not_as_no_calls() {
    let dir = tempfile::tempdir().unwrap();
    let missing = crate::call_history::CallHistoryStore::new(dir.path().join("absent.storedata"));
    let error = CallTimelineSource::new(missing)
        .collect(&TimelineRequest::default())
        .unwrap_err();
    assert!(error.contains("not found"));

    // A store whose file exists but cannot be opened is a permission finding.
    let message = permission_aware_error(CallHistoryError::PermissionDenied {
        path: dir.path().join("CallHistory.storedata"),
        detail: "Operation not permitted".to_string(),
        hint: "Give Proxy Full Disk Access",
    });
    assert!(message.starts_with("Call history is unreadable:"));
    assert!(message.contains("Full Disk Access"));
}

#[test]
fn the_fused_timeline_is_bounded_and_ordered() {
    let (_dir, store) = crate::call_history::tests::fixture();
    let assembler = assembler_for(&store);
    let report = assembler.assemble(&TimelineRequest {
        limit: 2,
        ..TimelineRequest::default()
    });
    assert_eq!(report.count, 2);
    assert_eq!(report.limit, 2);
    assert_eq!(report.items[0].source, ContextSource::Party);
    assert_eq!(report.items[1].source, ContextSource::Messages);

    let clamped = assembler.assemble(&TimelineRequest {
        limit: 10_000,
        ..TimelineRequest::default()
    });
    assert_eq!(clamped.limit, MAX_LIMIT);

    let window = assembler.assemble(&TimelineRequest {
        since: Some(at(12, 22, 21) + chrono::Duration::minutes(30)),
        until: Some(at(12, 23, 0)),
        ..TimelineRequest::default()
    });
    assert_eq!(window.count, 2);
    assert_eq!(
        window.items.iter().map(|item| item.source).collect::<Vec<_>>(),
        vec![ContextSource::Messages, ContextSource::Calls]
    );
}

#[test]
fn a_contact_scopes_texts_mail_party_and_calls_together() {
    let (_dir, store) = crate::call_history::tests::fixture();
    let assembler = assembler_for(&store);
    let report = assembler.assemble(&TimelineRequest {
        contact: Some("+14155550123".to_string()),
        ..TimelineRequest::default()
    });
    // One number scopes all three sources that know it, and excludes the email.
    assert_eq!(report.count, 3);
    let counts = report
        .sources
        .iter()
        .map(|status| (status.source, status.returned))
        .collect::<Vec<_>>();
    assert_eq!(
        counts,
        vec![
            (ContextSource::Calls, 1),
            (ContextSource::Messages, 1),
            (ContextSource::Mail, 0),
            (ContextSource::Party, 1),
        ]
    );
    let calls = report
        .items
        .iter()
        .filter(|item| item.source == ContextSource::Calls)
        .collect::<Vec<_>>();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].id, "uid-8");
}

#[test]
fn a_source_with_no_items_in_window_is_not_an_error() {
    let (_dir, store) = crate::call_history::tests::fixture();
    let items = CallTimelineSource::new(store)
        .collect(&TimelineRequest {
            since: Some(at(1, 1, 0)),
            until: Some(at(1, 2, 0)),
            ..TimelineRequest::default()
        })
        .unwrap();
    assert!(items.is_empty());
}
