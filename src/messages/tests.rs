use super::*;
use chrono::Duration as ChronoDuration;

fn attributed(text: &str) -> Vec<u8> {
    let mut blob = b"prefixNSString".to_vec();
    blob.extend_from_slice(&[1, 0, 0x84, 1, b'+']);
    if text.len() < 0x80 {
        blob.push(text.len() as u8);
    } else {
        blob.push(0x81);
        blob.extend_from_slice(&(text.len() as u16).to_le_bytes());
    }
    blob.extend_from_slice(text.as_bytes());
    blob
}

fn attributed_with_mentions(text: &str, mentions: &[&str]) -> Vec<u8> {
    let mut blob = attributed(text);
    for handle in mentions {
        blob.extend_from_slice(&[0x84, 0x01, b'+']);
        blob.push(MENTION_KEY.len() as u8);
        blob.extend_from_slice(MENTION_KEY);
        // Simulate typedstream NSString backreference followed by \x01+ and length-prefixed handle
        blob.extend_from_slice(&[0x86, 0x84, 0x02, 0x94, 0x84, 0x01, b'+']);
        blob.push(handle.len() as u8);
        blob.extend_from_slice(handle.as_bytes());
    }
    blob
}

fn create_address_book(path: &Path) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE ZABCDRECORD (
            Z_PK INTEGER PRIMARY KEY,
            ZFIRSTNAME TEXT,
            ZLASTNAME TEXT,
            ZORGANIZATION TEXT,
            ZNICKNAME TEXT
        );
        CREATE TABLE ZABCDPHONENUMBER (
            Z_PK INTEGER PRIMARY KEY,
            ZOWNER INTEGER,
            ZFULLNUMBER TEXT
        );
        CREATE TABLE ZABCDEMAILADDRESS (
            Z_PK INTEGER PRIMARY KEY,
            ZOWNER INTEGER,
            ZADDRESSNORMALIZED TEXT
        );
        INSERT INTO ZABCDRECORD VALUES (1, 'Alice', 'Smith', 'Proxy Inc', NULL);
        INSERT INTO ZABCDPHONENUMBER VALUES (1, 1, '(415) 555-1234');
        INSERT INTO ZABCDEMAILADDRESS VALUES (1, 1, 'alice@example.com');
        INSERT INTO ZABCDRECORD VALUES (2, NULL, NULL, 'Acme Corp', NULL);
        INSERT INTO ZABCDPHONENUMBER VALUES (2, 2, '+1 (650) 555-9876');
        "#,
    )
    .unwrap();
}

fn fixture() -> (tempfile::TempDir, MessagesStore) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chat.db");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        r#"
        PRAGMA journal_mode = WAL;
        CREATE TABLE chat (ROWID INTEGER PRIMARY KEY, guid TEXT, chat_identifier TEXT, room_name TEXT, display_name TEXT, service_name TEXT);
        CREATE TABLE handle (ROWID INTEGER PRIMARY KEY, id TEXT, service TEXT);
        CREATE TABLE chat_handle_join (chat_id INTEGER, handle_id INTEGER);
        CREATE TABLE message (
            ROWID INTEGER PRIMARY KEY, guid TEXT, date INTEGER, text TEXT, attributedBody BLOB,
            is_from_me INTEGER, handle_id INTEGER, service TEXT, subject TEXT,
            associated_message_guid TEXT, associated_message_type INTEGER,
            associated_message_emoji TEXT, thread_originator_guid TEXT,
            thread_originator_part TEXT
        );
        CREATE TABLE chat_message_join (chat_id INTEGER, message_id INTEGER);
        CREATE TABLE attachment (
            ROWID INTEGER PRIMARY KEY, transfer_name TEXT, filename TEXT, mime_type TEXT,
            uti TEXT, total_bytes INTEGER, is_sticker INTEGER
        );
        CREATE TABLE message_attachment_join (message_id INTEGER, attachment_id INTEGER);
        INSERT INTO chat VALUES (1, 'iMessage;-;chat123', 'chat123', 'chat123', 'Friends', 'iMessage');
        INSERT INTO handle VALUES (1, '+14155551234', 'iMessage');
        INSERT INTO chat_handle_join VALUES (1, 1);
        "#,
    )
    .unwrap();
    let now = Utc::now();
    conn.execute(
        "INSERT INTO message VALUES (1, 'msg-old', ?1, 'older', NULL, 0, 1, 'iMessage', NULL, NULL, NULL, NULL, NULL, NULL)",
        params![to_apple_nanoseconds(now - ChronoDuration::minutes(2))],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO message VALUES (2, 'msg-new', ?1, NULL, ?2, 1, NULL, 'iMessage', NULL, NULL, NULL, NULL, NULL, NULL)",
        params![to_apple_nanoseconds(now), attributed("typed body")],
    )
    .unwrap();
    conn.execute_batch(
        "INSERT INTO chat_message_join VALUES (1, 1); INSERT INTO chat_message_join VALUES (1, 2);",
    )
    .unwrap();
    drop(conn);
    let ab_path = dir.path().join("AddressBook-v22.abcddb");
    create_address_book(&ab_path);
    let store = MessagesStore::new(path).with_address_book_paths([ab_path]);
    (dir, store)
}

#[test]
fn attributed_body_supports_short_and_extended_lengths() {
    assert_eq!(
        extract_attributed_body(&attributed("hello")).as_deref(),
        Some("hello")
    );
    let long = "x".repeat(300);
    assert_eq!(
        extract_attributed_body(&attributed(&long)).as_deref(),
        Some(long.as_str())
    );
    assert_eq!(extract_attributed_body(b"not a typedstream"), None);
}

#[test]
fn apple_timestamp_round_trips_current_dates() {
    let now = Utc::now();
    let encoded = to_apple_nanoseconds(now);
    let decoded = DateTime::parse_from_rfc3339(&apple_timestamp_rfc3339(encoded).unwrap())
        .unwrap()
        .with_timezone(&Utc);
    assert!((decoded - now).num_milliseconds().abs() <= 1);
}

#[test]
fn read_only_fixture_returns_stable_newest_first_records() {
    let (_dir, store) = fixture();
    let access = store.check_access().unwrap();
    assert_eq!(access.chat_count, 1);
    assert_eq!(access.message_count, 2);
    assert_eq!(access.error, None);

    let chats = store.chats(20, 0).unwrap();
    assert_eq!(chats.len(), 1);
    assert_eq!(chats[0].guid, "iMessage;-;chat123");
    assert_eq!(chats[0].participants, vec!["+14155551234"]);
    assert_eq!(
        chats[0].participant_names,
        vec![ParticipantInfo {
            handle: "+14155551234".to_string(),
            name: Some("Alice Smith".to_string()),
        }]
    );

    let messages = store.messages(MessageQuery::default()).unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].guid, "msg-new");
    assert_eq!(messages[0].text, "typed body");
    assert_eq!(messages[1].text, "older");
    assert_eq!(messages[1].sender.as_deref(), Some("+14155551234"));
    assert_eq!(messages[1].sender_name.as_deref(), Some("Alice Smith"));
}

#[test]
fn contact_resolution_populates_direct_chat_display_name_and_sources_db() {
    let (dir, store) = fixture();
    let source_dir = dir.path().join("Sources/source-1");
    std::fs::create_dir_all(&source_dir).unwrap();
    let source_ab = source_dir.join("AddressBook-v22.abcddb");
    create_address_book(&source_ab);

    let conn = Connection::open(store.path()).unwrap();
    conn.execute(
        "INSERT INTO chat VALUES (2, 'iMessage;-;+16505559876', '+16505559876', NULL, NULL, 'iMessage')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO handle VALUES (2, '+16505559876', 'iMessage')",
        [],
    )
    .unwrap();
    conn.execute("INSERT INTO chat_handle_join VALUES (2, 2)", [])
        .unwrap();
    drop(conn);

    let store = MessagesStore::new(store.path()).with_address_book_paths([source_ab]);
    let chats = store.chats(20, 0).unwrap();
    let direct = chats.iter().find(|c| c.row_id == 2).unwrap();
    assert_eq!(direct.display_name.as_deref(), Some("Acme Corp"));
    assert_eq!(
        direct.participant_names,
        vec![ParticipantInfo {
            handle: "+16505559876".to_string(),
            name: Some("Acme Corp".to_string()),
        }]
    );
}

#[test]
fn inline_reply_context_resolves_originator_with_or_without_part_prefix() {
    let (_dir, store) = fixture();
    let conn = Connection::open(store.path()).unwrap();
    let now = Utc::now();
    conn.execute(
        "INSERT INTO message VALUES (3, 'msg-reply', ?1, 'replying to you', NULL, 1, NULL, 'iMessage', NULL, NULL, NULL, NULL, 'p:0/msg-old', '0:0:5')",
        params![to_apple_nanoseconds(now + ChronoDuration::seconds(10))],
    )
    .unwrap();
    conn.execute("INSERT INTO chat_message_join VALUES (1, 3)", [])
        .unwrap();
    drop(conn);

    let messages = store.messages(MessageQuery::default()).unwrap();
    let reply = messages.iter().find(|m| m.guid == "msg-reply").unwrap();
    assert_eq!(reply.reply_to_guid.as_deref(), Some("p:0/msg-old"));
    assert_eq!(
        reply.reply_to,
        Some(ReplySummary {
            row_id: 1,
            guid: "msg-old".to_string(),
            sender: Some("+14155551234".to_string()),
            sender_name: Some("Alice Smith".to_string()),
            is_from_me: false,
            text: "older".to_string(),
        })
    );
}

#[test]
fn attributed_mentions_extracts_handles_and_resolves_contact_names() {
    let (_dir, store) = fixture();
    let blob = attributed_with_mentions(
        "Hey Alice and Bob",
        &["+14155551234", "alice@example.com", "+12125550199"],
    );
    let handles = extract_attributed_mentions(&blob);
    assert_eq!(
        handles,
        vec![
            "+14155551234".to_string(),
            "alice@example.com".to_string(),
            "+12125550199".to_string()
        ]
    );

    let conn = Connection::open(store.path()).unwrap();
    let now = Utc::now();
    conn.execute(
        "INSERT INTO message VALUES (4, 'msg-mention', ?1, NULL, ?2, 0, 1, 'iMessage', NULL, NULL, NULL, NULL, NULL, NULL)",
        params![to_apple_nanoseconds(now + ChronoDuration::seconds(20)), blob],
    )
    .unwrap();
    conn.execute("INSERT INTO chat_message_join VALUES (1, 4)", [])
        .unwrap();
    drop(conn);

    let messages = store.messages(MessageQuery::default()).unwrap();
    let msg = messages.iter().find(|m| m.guid == "msg-mention").unwrap();
    assert_eq!(msg.text, "Hey Alice and Bob");
    assert_eq!(
        msg.mentions,
        vec![
            Mention {
                handle: "+14155551234".to_string(),
                name: Some("Alice Smith".to_string()),
            },
            Mention {
                handle: "alice@example.com".to_string(),
                name: Some("Alice Smith".to_string()),
            },
            Mention {
                handle: "+12125550199".to_string(),
                name: None,
            },
        ]
    );
}

#[test]
fn reactions_aggregate_adds_and_fold_removals_on_target_messages() {
    let (_dir, store) = fixture();
    let conn = Connection::open(store.path()).unwrap();
    let now = Utc::now();
    conn.execute(
        "INSERT INTO handle VALUES (2, 'alice@example.com', 'iMessage')",
        [],
    )
    .unwrap();
    // 1) +14155551234 adds a heart (2000) to p:0/msg-old
    conn.execute(
        "INSERT INTO message VALUES (10, 'tap-1', ?1, 'Loved an image', NULL, 0, 1, 'iMessage', NULL, 'p:0/msg-old', 2000, NULL, NULL, NULL)",
        params![to_apple_nanoseconds(now + ChronoDuration::seconds(1))],
    )
    .unwrap();
    // 2) Me adds a custom emoji (2006) to p:1/msg-old
    conn.execute(
        "INSERT INTO message VALUES (11, 'tap-2', ?1, 'Reacted 🔥', NULL, 1, NULL, 'iMessage', NULL, 'p:1/msg-old', 2006, '🔥', NULL, NULL)",
        params![to_apple_nanoseconds(now + ChronoDuration::seconds(2))],
    )
    .unwrap();
    // 3) alice@example.com adds a like (2001) to msg-old
    conn.execute(
        "INSERT INTO message VALUES (12, 'tap-3', ?1, 'Liked', NULL, 0, 2, 'iMessage', NULL, 'msg-old', 2001, NULL, NULL, NULL)",
        params![to_apple_nanoseconds(now + ChronoDuration::seconds(3))],
    )
    .unwrap();
    // 4) +14155551234 removes heart (3000) from p:0/msg-old
    conn.execute(
        "INSERT INTO message VALUES (13, 'tap-4', ?1, 'Removed a heart', NULL, 0, 1, 'iMessage', NULL, 'p:0/msg-old', 3000, NULL, NULL, NULL)",
        params![to_apple_nanoseconds(now + ChronoDuration::seconds(4))],
    )
    .unwrap();
    conn.execute_batch(
        "INSERT INTO chat_message_join VALUES (1, 10);
         INSERT INTO chat_message_join VALUES (1, 11);
         INSERT INTO chat_message_join VALUES (1, 12);
         INSERT INTO chat_message_join VALUES (1, 13);",
    )
    .unwrap();
    drop(conn);

    let messages = store.messages(MessageQuery::default()).unwrap();
    let target = messages.iter().find(|m| m.guid == "msg-old").unwrap();
    assert_eq!(
        target.reactions,
        vec![
            AppliedReaction {
                kind: "emoji".to_string(),
                emoji: Some("🔥".to_string()),
                sender: None,
                sender_name: None,
                is_from_me: true,
            },
            AppliedReaction {
                kind: "like".to_string(),
                emoji: None,
                sender: Some("alice@example.com".to_string()),
                sender_name: Some("Alice Smith".to_string()),
                is_from_me: false,
            },
        ]
    );
}

#[test]
fn access_check_reports_missing_history_without_failing_the_tool() {
    let dir = tempfile::tempdir().unwrap();
    let store = MessagesStore::new(dir.path().join("missing-chat.db"));

    let access = store.check_access().unwrap();

    assert!(!access.readable);
    assert_eq!(access.chat_count, 0);
    assert!(access.error.unwrap().contains("has not been created"));
}

#[test]
fn filters_and_search_share_the_typed_body_path() {
    let (_dir, store) = fixture();
    let query = MessageQuery {
        chat: Some("chat123".to_string()),
        handle: None,
        since: Some(Utc::now() - ChronoDuration::hours(1)),
        until: None,
        limit: 10,
        offset: 0,
    };
    let messages = store.messages(query.clone()).unwrap();
    assert_eq!(messages.len(), 2);
    let matches = store.search("typed", query).unwrap();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].guid, "msg-new");
}

#[test]
fn date_bounds_are_inclusive_since_and_exclusive_until() {
    let (_dir, store) = fixture();
    let now = Utc::now();
    let messages = store
        .messages(MessageQuery {
            chat: None,
            handle: None,
            since: Some(now - ChronoDuration::minutes(1)),
            until: Some(now + ChronoDuration::seconds(1)),
            limit: 10,
            offset: 0,
        })
        .unwrap();

    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].guid, "msg-new");
}

fn search_dataset(
    count: usize,
    matched: &[i64],
    duplicate_join: Option<i64>,
) -> (tempfile::TempDir, MessagesStore) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chat.db");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE chat (ROWID INTEGER PRIMARY KEY, guid TEXT, chat_identifier TEXT, room_name TEXT, display_name TEXT, service_name TEXT);
        CREATE TABLE handle (ROWID INTEGER PRIMARY KEY, id TEXT, service TEXT);
        CREATE TABLE chat_handle_join (chat_id INTEGER, handle_id INTEGER);
        CREATE TABLE message (
            ROWID INTEGER PRIMARY KEY, guid TEXT, date INTEGER, text TEXT, attributedBody BLOB,
            is_from_me INTEGER, handle_id INTEGER, service TEXT, subject TEXT,
            associated_message_guid TEXT, associated_message_type INTEGER,
            associated_message_emoji TEXT, thread_originator_guid TEXT,
            thread_originator_part TEXT
        );
        CREATE TABLE chat_message_join (chat_id INTEGER, message_id INTEGER);
        CREATE TABLE attachment (
            ROWID INTEGER PRIMARY KEY, transfer_name TEXT, filename TEXT, mime_type TEXT,
            uti TEXT, total_bytes INTEGER, is_sticker INTEGER
        );
        CREATE TABLE message_attachment_join (message_id INTEGER, attachment_id INTEGER);
        INSERT INTO chat VALUES (1, 'iMessage;-;chat123', 'chat123', 'chat123', 'Friends', 'iMessage');
        INSERT INTO chat VALUES (2, 'iMessage;-;chat456', 'chat456', 'chat456', 'Other', 'iMessage');
        "#,
    )
    .unwrap();
    // The oldest row sits 400 days back, so a default window shorter than all
    // history would miss it.
    let base = to_apple_nanoseconds(Utc::now() - ChronoDuration::days(400));
    for row_id in 1..=count as i64 {
        let text = if matched.contains(&row_id) {
            format!("dinner plan {row_id}")
        } else {
            format!("plain message {row_id}")
        };
        let date = base + row_id * 1_000_000_000;
        conn.execute(
            "INSERT INTO message (ROWID, guid, date, text, attributedBody, is_from_me, handle_id, service, subject) VALUES (?1, ?2, ?3, ?4, NULL, 0, NULL, 'iMessage', NULL)",
            params![row_id, format!("g{row_id}"), date, text],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO chat_message_join VALUES (1, ?1)",
            params![row_id],
        )
        .unwrap();
    }
    if let Some(row_id) = duplicate_join {
        conn.execute(
            "INSERT INTO chat_message_join VALUES (2, ?1)",
            params![row_id],
        )
        .unwrap();
    }
    drop(conn);
    let store = MessagesStore::new(path);
    (dir, store)
}

fn search_query(limit: usize, offset: usize) -> MessageQuery {
    MessageQuery {
        chat: None,
        handle: None,
        since: None,
        until: None,
        limit,
        offset,
    }
}

#[test]
fn search_finds_matches_older_than_the_newest_two_hundred_rows() {
    let (_dir, store) = search_dataset(350, &[1], None);

    let matches = store.search("DINNER", search_query(50, 0)).unwrap();

    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].guid, "g1");
}

#[test]
fn search_pages_every_match_without_gaps_or_duplicates() {
    let matched: Vec<i64> = (1..=620).collect();
    let (_dir, store) = search_dataset(700, &matched, Some(300));
    let mut seen = Vec::new();
    for offset in (0..=600).step_by(200) {
        let page = store.search("dinner", search_query(200, offset)).unwrap();
        let expected_len = if offset == 600 { 20 } else { 200 };
        assert_eq!(
            page.len(),
            expected_len,
            "unexpected page size at offset {offset}"
        );
        seen.extend(page.into_iter().map(|message| message.guid));
    }

    assert_eq!(seen.len(), 620, "every match must appear once across pages");
    let unique: HashSet<_> = seen.iter().collect();
    assert_eq!(unique.len(), 620, "pages must not repeat a message");
    assert_eq!(seen.first().map(String::as_str), Some("g620"));
    assert_eq!(seen.last().map(String::as_str), Some("g1"));
}

#[test]
fn search_folds_non_ascii_case_in_the_prefilter() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chat.db");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE chat (ROWID INTEGER PRIMARY KEY, guid TEXT, chat_identifier TEXT, room_name TEXT, display_name TEXT, service_name TEXT);
        CREATE TABLE handle (ROWID INTEGER PRIMARY KEY, id TEXT, service TEXT);
        CREATE TABLE chat_handle_join (chat_id INTEGER, handle_id INTEGER);
        CREATE TABLE message (
            ROWID INTEGER PRIMARY KEY, guid TEXT, date INTEGER, text TEXT, attributedBody BLOB,
            is_from_me INTEGER, handle_id INTEGER, service TEXT, subject TEXT,
            associated_message_guid TEXT, associated_message_type INTEGER,
            associated_message_emoji TEXT, thread_originator_guid TEXT,
            thread_originator_part TEXT
        );
        CREATE TABLE chat_message_join (chat_id INTEGER, message_id INTEGER);
        CREATE TABLE attachment (
            ROWID INTEGER PRIMARY KEY, transfer_name TEXT, filename TEXT, mime_type TEXT,
            uti TEXT, total_bytes INTEGER, is_sticker INTEGER
        );
        CREATE TABLE message_attachment_join (message_id INTEGER, attachment_id INTEGER);
        INSERT INTO chat VALUES (1, 'iMessage;-;chat123', 'chat123', 'chat123', 'Friends', 'iMessage');
        "#,
    )
    .unwrap();
    conn.execute(
        "INSERT INTO message (ROWID, guid, date, text, is_from_me, service) VALUES (1, 'g-accent', ?1, 'ÉCOLE DE DANSE', 0, 'iMessage')",
        params![to_apple_nanoseconds(Utc::now())],
    )
    .unwrap();
    conn.execute_batch("INSERT INTO chat_message_join VALUES (1, 1);")
        .unwrap();
    drop(conn);
    let store = MessagesStore::new(path);

    let matches = store.search("école", search_query(10, 0)).unwrap();

    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].guid, "g-accent");
}

#[test]
fn search_rejects_typedstream_bytes_outside_the_decoded_body() {
    let (_dir, store) = search_dataset(1, &[], None);
    // Rewrite row 1 as an attributed-body-only message whose blob mentions
    // "dinner" after the decoded NSString payload.
    let dir_path = store.path().to_path_buf();
    let conn = Connection::open(&dir_path).unwrap();
    let mut blob = attributed("hello there");
    blob.extend_from_slice(b" dinner ");
    conn.execute(
        "UPDATE message SET text = NULL, attributedBody = ?1 WHERE ROWID = 1",
        params![blob],
    )
    .unwrap();
    drop(conn);

    assert!(store
        .search("dinner", search_query(10, 0))
        .unwrap()
        .is_empty());
    let decoded = store.search("hello", search_query(10, 0)).unwrap();
    assert_eq!(decoded.len(), 1);
    assert_eq!(decoded[0].text, "hello there");
}

#[test]
fn search_surfaces_schema_errors_instead_of_an_empty_list() {
    let (_dir, store) = search_dataset(3, &[1], None);
    let dir_path = store.path().to_path_buf();
    let conn = Connection::open(&dir_path).unwrap();
    conn.execute_batch("ALTER TABLE message DROP COLUMN attributedBody;")
        .unwrap();
    drop(conn);

    let error = store.search("dinner", search_query(10, 0)).unwrap_err();

    let text = error.to_string();
    assert!(
        text.contains("attributedBody"),
        "schema error should name the missing column, got: {text}"
    );
}

#[test]
fn search_folds_typedstream_text_not_its_framing() {
    let (_dir, store) = search_dataset(2, &[], None);
    let dir_path = store.path().to_path_buf();
    let conn = Connection::open(&dir_path).unwrap();
    // 64 and 65 UTF-8 bytes: the length tag is 0x40 ('@') then 0x41 ('A').
    // Folding the raw blob made the ASCII tag a letter before the sigma and
    // flipped its Unicode lowercase to final sigma.
    let long = format!("Σ {}", "x".repeat(62));
    let short = format!("Σ {}", "x".repeat(61));
    conn.execute(
        "UPDATE message SET text = NULL, attributedBody = ?1 WHERE ROWID = 1",
        params![attributed(&long)],
    )
    .unwrap();
    conn.execute(
        "UPDATE message SET text = NULL, attributedBody = ?1 WHERE ROWID = 2",
        params![attributed(&short)],
    )
    .unwrap();
    drop(conn);

    for query in ["σ xx", "Σ xx"] {
        let matches = store.search(query, search_query(10, 0)).unwrap();
        let guids: HashSet<_> = matches.into_iter().map(|message| message.guid).collect();
        assert_eq!(
            guids,
            HashSet::from(["g1".to_string(), "g2".to_string()]),
            "query {query} should match both typedstream lengths"
        );
    }
}

#[test]
fn search_orders_mixed_date_units_newest_first() {
    let (_dir, store) = search_dataset(2, &[1, 2], None);
    let dir_path = store.path().to_path_buf();
    let conn = Connection::open(&dir_path).unwrap();
    // Row 1 stores Apple seconds (700,000,000s ~ 2022); row 2 stores
    // nanoseconds (6e17ns ~ 2019). Row 1 is newer after normalization.
    conn.execute("UPDATE message SET date = 700000000 WHERE ROWID = 1", [])
        .unwrap();
    conn.execute(
        "UPDATE message SET date = 600000000000000000 WHERE ROWID = 2",
        [],
    )
    .unwrap();
    drop(conn);

    let matches = store.search("dinner", search_query(10, 0)).unwrap();
    let guids: Vec<_> = matches.into_iter().map(|message| message.guid).collect();
    assert_eq!(guids, vec!["g1".to_string(), "g2".to_string()]);
}
