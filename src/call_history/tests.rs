use std::path::Path;

use chrono::{TimeZone, Utc};
use rusqlite::{params, Connection};

use super::*;
use crate::messages::ContactMap;

const REAL_NEWEST_ZDATE: f64 = 819_669_500.904_289_01;

pub(crate) fn create_store(path: &Path) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE ZCALLRECORD (
            Z_PK INTEGER PRIMARY KEY, Z_ENT INTEGER, Z_OPT INTEGER,
            ZANSWERED INTEGER, ZAUTOANSWEREDREASON INTEGER, ZCALLDIRECTORYIDENTITYTYPE INTEGER,
            ZCALL_CATEGORY INTEGER, ZCALLTYPE INTEGER, ZDISCONNECTED_CAUSE INTEGER,
            ZFACE_TIME_DATA INTEGER, ZFILTERED_OUT_REASON INTEGER, ZHANDLE_TYPE INTEGER,
            ZHASMESSAGE INTEGER, ZJUNKCONFIDENCE INTEGER, ZNUMBER_AVAILABILITY INTEGER,
            ZORIGINATED INTEGER, ZREAD INTEGER, ZSCREENSHARINGTYPE INTEGER,
            ZUSEDEMERGENCYVIDEOSTREAMING INTEGER, ZVERIFICATIONSTATUS INTEGER,
            ZWASEMERGENCYCALL INTEGER, ZINITIATOR INTEGER, ZDATE TIMESTAMP, ZDURATION FLOAT,
            ZADDRESS VARCHAR, ZLOCATION VARCHAR, ZNAME VARCHAR, ZSERVICE_PROVIDER VARCHAR,
            ZUNIQUE_ID VARCHAR, ZORIGINATINGDEVICENAME VARCHAR
        );
        CREATE TABLE ZHANDLE (
            Z_PK INTEGER PRIMARY KEY, Z_ENT INTEGER, Z_OPT INTEGER,
            ZTYPE INTEGER, ZNORMALIZEDVALUE VARCHAR, ZVALUE VARCHAR
        );
        CREATE TABLE Z_2REMOTEPARTICIPANTHANDLES (
            Z_2REMOTEPARTICIPANTCALLS INTEGER, Z_4REMOTEPARTICIPANTHANDLES INTEGER,
            PRIMARY KEY (Z_2REMOTEPARTICIPANTCALLS, Z_4REMOTEPARTICIPANTHANDLES)
        );
        "#,
    )
    .unwrap();

    // Rows 1 to 7 are the real values this Mac's store held when the connector
    // was written. Row 8 is synthetic: the store carried no answered incoming
    // call, and the missed-versus-answered split needs one.
    // The service provider is what tells a phone call from a FaceTime call.
    let rows: [(i64, f64, f64, &str, Option<&str>, i64, i64, &str); 8] = [
        (1, 817_158_170.213_930_01, 0.0, "+13026126611", None, 0, 1, "com.apple.FaceTime"),
        (2, 817_234_534.024_838_09, 110.611_032_962_799_07, "+13026126611", None, 0, 1, "com.apple.FaceTime"),
        (3, 818_613_456.604_884_03, 0.0, "+19173558455", None, 0, 1, "com.apple.FaceTime"),
        (4, 819_299_922.021_173_95, 0.0, "+18662987830", None, 0, 0, "com.apple.Telephony"),
        (5, 819_307_497.017_179_01, 0.0, "+18662987830", None, 0, 0, "com.apple.Telephony"),
        (6, 819_666_643.013_287_07, 0.0, "+15184572008", None, 0, 0, "com.apple.Telephony"),
        (7, REAL_NEWEST_ZDATE, 39.854_900_002_479_553, "+12013125897", None, 0, 1, "com.apple.FaceTime"),
        (8, 818_000_000.0, 63.5, "+14155550123", Some("Alice Smith"), 1, 0, "com.apple.Telephony"),
    ];
    for (pk, zdate, duration, address, name, answered, originated, provider) in rows {
        conn.execute(
            "INSERT INTO ZCALLRECORD
             (Z_PK, ZDATE, ZDURATION, ZADDRESS, ZNAME, ZANSWERED, ZORIGINATED,
              ZCALLTYPE, ZHANDLE_TYPE, ZREAD, ZWASEMERGENCYCALL, ZUNIQUE_ID, ZSERVICE_PROVIDER)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, 2, 1, 0, ?8, ?9)",
            params![
                pk,
                zdate,
                duration,
                address,
                name,
                answered,
                originated,
                format!("uid-{pk}"),
                provider
            ],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO ZHANDLE (Z_PK, ZTYPE, ZNORMALIZEDVALUE, ZVALUE) VALUES (10, 0, 'bob@example.com', 'bob@example.com')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO Z_2REMOTEPARTICIPANTHANDLES VALUES (8, 10)",
        [],
    )
    .unwrap();
}

pub(crate) fn fixture() -> (tempfile::TempDir, CallHistoryStore) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("CallHistory.storedata");
    create_store(&path);
    let store = CallHistoryStore::new(path);
    (dir, store)
}

#[test]
fn core_data_timestamp_converts_a_real_row_to_its_known_date() {
    // ZDATE 819669500.90428901, the newest row this Mac's store held.
    assert_eq!(
        core_data_seconds_rfc3339(REAL_NEWEST_ZDATE).as_deref(),
        Some("2026-12-22T21:58:20.904Z")
    );
    assert_eq!(
        core_data_seconds_rfc3339(0.0).as_deref(),
        Some("2001-01-01T00:00:00.000Z")
    );
    // A Unix-epoch reading of the same number would land 31 years early, so the
    // conversion is checked in both directions.
    let date = Utc.with_ymd_and_hms(2026, 12, 22, 21, 58, 20).unwrap();
    assert!((datetime_to_core_data_seconds(date) - REAL_NEWEST_ZDATE).abs() < 1.0);
    assert_eq!(
        core_data_seconds_to_datetime(REAL_NEWEST_ZDATE)
            .unwrap()
            .timestamp(),
        1_797_976_700
    );
}

#[test]
fn missed_and_answered_calls_stay_distinct() {
    let (_dir, store) = fixture();
    let all = store.calls(CallQuery::default()).unwrap();
    assert_eq!(all.len(), 8);

    let missed = store
        .calls(CallQuery {
            direction: Some(CallDirection::Missed),
            ..CallQuery::default()
        })
        .unwrap();
    assert_eq!(missed.len(), 3);
    for call in &missed {
        assert_eq!(call.direction, CallDirection::Missed);
        assert!(!call.answered);
        assert!(!call.originated);
        assert_eq!(call.duration_seconds, 0.0);
    }

    let incoming = store
        .calls(CallQuery {
            direction: Some(CallDirection::Incoming),
            ..CallQuery::default()
        })
        .unwrap();
    assert_eq!(incoming.len(), 1);
    assert_eq!(incoming[0].row_id, 8);
    assert!(incoming[0].answered);
    assert!(!incoming[0].originated);
    assert_eq!(incoming[0].name.as_deref(), Some("Alice Smith"));
    assert_eq!(incoming[0].duration_seconds, 63.5);
    assert_eq!(
        incoming[0].remote_participants,
        vec!["bob@example.com".to_string()]
    );

    let outgoing = store
        .calls(CallQuery {
            direction: Some(CallDirection::Outgoing),
            ..CallQuery::default()
        })
        .unwrap();
    assert_eq!(outgoing.len(), 4);
    assert!(outgoing.iter().all(|call| call.originated));
    assert_eq!(outgoing[0].row_id, 7);
    assert_eq!(outgoing[0].duration_seconds, 39.855);
    assert_eq!(
        outgoing[0].started_at.as_deref(),
        Some("2026-12-22T21:58:20.904Z")
    );

    let missed_and_incoming = missed.len() + incoming.len() + outgoing.len();
    assert_eq!(missed_and_incoming, all.len());
}

#[test]
fn missing_store_and_empty_store_report_different_statuses() {
    let dir = tempfile::tempdir().unwrap();
    let missing = CallHistoryStore::new(dir.path().join("CallHistory.storedata"));
    let missing_access = missing.check_access().unwrap();
    assert_eq!(missing_access.status, CallStatus::Missing);
    assert!(!missing_access.readable);
    assert!(!missing_access.denied);
    assert!(missing_access.error.is_some());
    assert!(matches!(
        missing.calls(CallQuery::default()),
        Err(CallHistoryError::StoreNotFound(_))
    ));

    let empty_path = dir.path().join("empty.storedata");
    create_store(&empty_path);
    let empty = CallHistoryStore::new(&empty_path);
    let empty_access = empty.check_access().unwrap();
    assert_eq!(empty_access.status, CallStatus::Empty);
    assert!(empty_access.readable);
    assert!(!empty_access.denied);
    assert_eq!(empty_access.call_count, 0);
    assert_eq!(empty_access.newest_call_at, None);
    assert!(empty_access.error.is_none());
    assert!(empty.calls(CallQuery::default()).unwrap().is_empty());

    assert_ne!(missing_access.status, empty_access.status);
    assert_ne!(missing_access.readable, empty_access.readable);
}

#[test]
fn a_denied_store_is_a_permission_finding_not_an_empty_history() {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("CallHistory.storedata");
        create_store(&path);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root ignores file modes, so skip rather than assert a lie.
        if std::fs::File::open(&path).is_ok() {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            eprintln!("skipping denied-store check: this process can read a 0000 file");
            return;
        }

        let store = CallHistoryStore::new(&path);
        let access = store.check_access().unwrap();
        assert_eq!(access.status, CallStatus::Denied);
        assert!(!access.readable);
        assert!(access.denied);
        assert!(access.error.is_some());
        assert_ne!(access.status, CallStatus::Empty);
        match store.calls(CallQuery::default()) {
            Err(error) => {
                assert!(error.is_permission_denied());
                assert!(error.to_string().contains("Full Disk Access"));
            }
            Ok(calls) => panic!("denied store returned {calls:?} instead of an error"),
        }

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
}

#[test]
fn calls_that_live_only_in_the_write_ahead_log_are_read() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("CallHistory.storedata");
    create_store(&path);

    // Hold a writer open with autocheckpoint off so the newest call stays in
    // the WAL, which is exactly the state this Mac's store was in.
    let writer = Connection::open(&path).unwrap();
    writer.pragma_update(None, "journal_mode", "WAL").unwrap();
    writer.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    writer
        .execute(
            "INSERT INTO ZCALLRECORD (Z_PK, ZDATE, ZDURATION, ZADDRESS, ZANSWERED, ZORIGINATED, ZCALLTYPE)
             VALUES (99, ?1, 12.0, '+15550001111', 1, 0, 1)",
            params![REAL_NEWEST_ZDATE + 600.0],
        )
        .unwrap();

    let immutable = Connection::open_with_flags(
        format!("file:{}?immutable=1", path.display()),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .unwrap();
    let ignored_wal: i64 = immutable
        .query_row("SELECT COUNT(*) FROM ZCALLRECORD WHERE Z_PK = 99", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(
        ignored_wal, 0,
        "an immutable read must be the case that silently loses the newest calls"
    );
    drop(immutable);

    let store = CallHistoryStore::new(&path);
    let calls = store.calls(CallQuery::default()).unwrap();
    assert_eq!(calls.len(), 9);
    assert_eq!(calls[0].row_id, 99);
    assert_eq!(
        calls[0].started_at.as_deref(),
        Some("2026-12-22T22:08:20.904Z")
    );
    let access = store.check_access().unwrap();
    let snapshot = access.snapshot.expect("snapshot receipt");
    assert!(snapshot.wal_present);
    assert!(snapshot.wal_bytes > 0);
    assert_eq!(snapshot.source, path);
    drop(writer);
}

#[test]
fn queries_are_bounded_by_window_direction_and_limit() {
    let (_dir, store) = fixture();
    let cutoff = core_data_seconds_to_datetime(818_613_456.604_884_03).unwrap();
    let since = store
        .calls(CallQuery {
            since: Some(cutoff + chrono::Duration::seconds(1)),
            ..CallQuery::default()
        })
        .unwrap();
    assert_eq!(since.len(), 4);
    assert!(since.iter().all(|call| call.row_id >= 4));

    let until = store
        .calls(CallQuery {
            until: Some(core_data_seconds_to_datetime(819_666_643.013_287_07).unwrap()),
            ..CallQuery::default()
        })
        .unwrap();
    assert_eq!(until.len(), 6);
    assert!(until.iter().all(|call| call.row_id != 6));

    let limited = store
        .calls(CallQuery {
            limit: 2,
            ..CallQuery::default()
        })
        .unwrap();
    assert_eq!(limited.len(), 2);
    let offset = store
        .calls(CallQuery {
            limit: 2,
            offset: 2,
            ..CallQuery::default()
        })
        .unwrap();
    assert_eq!(offset.len(), 2);
    assert_ne!(limited[0].row_id, offset[0].row_id);
    assert_eq!(bounded_limit(0), 1);
    assert_eq!(bounded_limit(10_000), MAX_LIMIT);

    assert!(matches!(
        store.calls(CallQuery {
            since: Some(Utc::now()),
            until: Some(Utc::now() - chrono::Duration::days(1)),
            ..CallQuery::default()
        }),
        Err(CallHistoryError::InvalidArgument(_))
    ));
}

#[test]
fn a_handle_filter_matches_the_stored_address_or_its_digits() {
    let (_dir, store) = fixture();
    let exact = store
        .calls(CallQuery {
            handle: Some("+18662987830".to_string()),
            ..CallQuery::default()
        })
        .unwrap();
    assert_eq!(exact.len(), 2);
    let digits = store
        .calls(CallQuery {
            handle: Some("(866) 298-7830".to_string()),
            ..CallQuery::default()
        })
        .unwrap();
    assert_eq!(digits.len(), 2);
    assert_eq!(exact[0].row_id, digits[0].row_id);
}

#[test]
fn a_readable_file_without_the_call_table_is_unsupported_not_empty() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("CallHistory.storedata");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch("CREATE TABLE ZOTHER (Z_PK INTEGER PRIMARY KEY);")
        .unwrap();
    drop(conn);

    let store = CallHistoryStore::new(&path);
    let access = store.check_access().unwrap();
    assert_eq!(access.status, CallStatus::UnsupportedSchema);
    assert!(!access.readable);
    assert!(!access.denied);
    assert_ne!(access.status, CallStatus::Empty);
    assert!(matches!(
        store.calls(CallQuery::default()),
        Err(CallHistoryError::UnsupportedSchema(_))
    ));
}

#[test]
fn a_store_missing_optional_columns_still_answers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("CallHistory.storedata");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE ZCALLRECORD (
            Z_PK INTEGER PRIMARY KEY, ZDATE TIMESTAMP, ZANSWERED INTEGER, ZORIGINATED INTEGER
        );
        INSERT INTO ZCALLRECORD VALUES (1, 819669500.90428901, 0, 0);
        "#,
    )
    .unwrap();
    drop(conn);

    let store = CallHistoryStore::new(&path);
    let calls = store.calls(CallQuery::default()).unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].direction, CallDirection::Missed);
    assert_eq!(calls[0].address, None);
    assert_eq!(calls[0].name, None);
    assert_eq!(calls[0].call_type, None);
    assert!(!calls[0].was_emergency);
    assert!(calls[0].remote_participants.is_empty());
}

#[test]
fn the_summary_names_the_number_the_service_and_the_direction() {
    let (_dir, store) = fixture();
    let calls = store.calls(CallQuery::default()).unwrap();
    let newest = calls.first().unwrap();
    assert_eq!(newest.service, CallService::FaceTime);
    assert_eq!(newest.service_provider.as_deref(), Some("com.apple.FaceTime"));
    assert_eq!(newest.call_id, "uid-7");
    assert_eq!(newest.summary(), "FaceTime call to +12013125897 (40s)");
    let missed = calls
        .iter()
        .find(|call| call.direction == CallDirection::Missed)
        .unwrap();
    assert_eq!(missed.service, CallService::Telephony);
    assert_eq!(missed.summary(), "Missed phone call from +18662987830");
}

#[test]
fn a_contact_resolver_names_the_other_side_of_a_call() {
    let (_dir, store) = fixture();
    let mut contacts = ContactMap::default();
    contacts.insert_contact("+18662987830", "Dana Reyes");
    let store = store.with_contacts(contacts);
    let calls = store.calls(CallQuery::default()).unwrap();
    let missed = calls
        .iter()
        .find(|call| call.direction == CallDirection::Missed)
        .unwrap();
    assert_eq!(missed.contact_name.as_deref(), Some("Dana Reyes"));
    assert_eq!(missed.summary(), "Missed phone call from Dana Reyes");
    assert_eq!(
        store.resolve_contact_name("(866) 298-7830").as_deref(),
        Some("Dana Reyes")
    );
}

#[test]
fn search_matches_numbers_names_and_services() {
    let (_dir, store) = fixture();
    let by_digits = store
        .search("8662987830", CallQuery::default())
        .unwrap();
    assert_eq!(by_digits.len(), 2);
    let by_service = store.search("facetime", CallQuery::default()).unwrap();
    assert_eq!(by_service.len(), 4);
    assert!(by_service
        .iter()
        .all(|call| call.service == CallService::FaceTime));
    let by_name = store.search("alice", CallQuery::default()).unwrap();
    assert_eq!(by_name.len(), 1);
    assert_eq!(by_name[0].row_id, 8);
    assert!(matches!(
        store.search("   ", CallQuery::default()),
        Err(CallHistoryError::InvalidArgument(_))
    ));
}

#[test]
fn the_service_provider_classifies_phone_and_facetime_calls() {
    assert_eq!(
        CallService::from_provider(Some("com.apple.Telephony")),
        CallService::Telephony
    );
    assert_eq!(
        CallService::from_provider(Some("com.apple.FaceTime")),
        CallService::FaceTime
    );
    assert_eq!(
        CallService::from_provider(Some("com.apple.CallKit.Calls")),
        CallService::CallKit
    );
    assert_eq!(CallService::from_provider(Some("com.vendor.voice")), CallService::Other);
    assert_eq!(CallService::from_provider(None), CallService::Other);
    assert_eq!(CallService::Telephony.label(), "phone call");
    assert_eq!(CallService::FaceTime.label(), "FaceTime call");
}

#[test]
#[ignore = "reads the live Continuity store on this Mac"]
fn real_store_probe() {
    let store = CallHistoryStore::default_for_current_user().unwrap();
    let access = store.check_access().unwrap();
    println!("{}", serde_json::to_string_pretty(&access).unwrap());
    let calls = store.calls(CallQuery::default()).unwrap();
    println!("{}", serde_json::to_string_pretty(&calls).unwrap());
    assert!(access.readable || access.denied || access.status == CallStatus::Missing);
}
