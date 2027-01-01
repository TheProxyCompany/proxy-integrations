//! End-to-end privacy stall exercise. Run with `cargo run --example messages_privacy` on macOS.
//! A child process in a synthetic app bundle uses an isolated HOME and a FIFO
//! instead of the approvals file. The live AX check requires an accessible
//! window. No window titles or tree contents are logged.
#[cfg(target_os = "macos")]
const STORE_TIMEOUT: &str = "The Messages or Contacts store did not respond within 3 seconds. A macOS permissions service (tccd) or a pending system prompt may be delaying access. Try again shortly.";
#[cfg(target_os = "macos")]
const CONSENT_TIMEOUT: &str = "direct_capture_consent_timeout: screen capture skipped. Reading ScreenCaptureApprovals.plist did not finish in time. A macOS privacy service (replayd or tccd) or a pending system prompt may be delaying access. The accessibility tree is unaffected.";
#[cfg(target_os = "macos")]
fn main() {
    use platform_macos::capture_consent::{capture_blocked_reason, CONSENT_REQUIRED_CODE};
    use proxy_integrations::messages::{MessageQuery, MessagesStore};
    use std::{
        fs,
        path::PathBuf,
        process::Command,
        sync::Barrier,
        thread,
        time::{Duration, Instant},
    };
    const PLIST: &str =
        "Library/Group Containers/group.com.apple.replayd/ScreenCaptureApprovals.plist";
    if std::env::args().nth(1).as_deref() != Some("--isolated") {
        let home = tempfile::Builder::new()
            .prefix("privacy-")
            .tempdir()
            .unwrap();
        let app = home.path().join("Fixture.app/Contents/MacOS/fixture");
        fs::create_dir_all(app.parent().unwrap()).unwrap();
        fs::copy(std::env::current_exe().unwrap(), &app).unwrap();
        let plist = home.path().join(PLIST);
        fs::create_dir_all(plist.parent().unwrap()).unwrap();
        assert!(Command::new("mkfifo")
            .arg(plist)
            .status()
            .unwrap()
            .success());
        let mut child = Command::new(app)
            .arg("--isolated")
            .env("HOME", home.path())
            .env_remove(platform_macos::capture_consent::ALLOW_ALERT_ENV)
            .spawn()
            .unwrap();
        let start = Instant::now();
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success());
                return;
            }
            if start.elapsed() > Duration::from_secs(100) {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("privacy exercise stalled");
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    let plist = home.join(PLIST);
    assert!(std::env::current_exe()
        .unwrap()
        .canonicalize()
        .unwrap()
        .starts_with(home.join("Fixture.app").canonicalize().unwrap()));
    let app = home.join("Fixture.app").canonicalize().unwrap();
    worker_failures();
    let messages = thread::spawn(move || {
        let db = home.join("chat.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL;
    CREATE TABLE chat(ROWID INTEGER PRIMARY KEY, guid, chat_identifier, display_name, service_name);
    CREATE TABLE chat_message_join(chat_id, message_id);
    CREATE TABLE chat_handle_join(chat_id, handle_id);
    CREATE TABLE handle(id);
    CREATE TABLE message(guid,date,text,attributedBody,is_from_me,handle_id,service,subject,associated_message_guid,associated_message_type,associated_message_emoji);
    CREATE TABLE message_attachment_join(message_id,attachment_id);
    CREATE TABLE attachment(transfer_name,filename,mime_type,uti,total_bytes,is_sticker,transfer_state);
    INSERT INTO chat VALUES(1,'fixture','fixture','fixture','iMessage');
    INSERT INTO message(guid,date,text,is_from_me) VALUES('synthetic',1000000000,'fixture',1);
    INSERT INTO chat_message_join VALUES(1,1);").unwrap();
        let store = MessagesStore::new(db).with_address_book_paths([]);
        let begin = Barrier::new(3);
        thread::scope(|scope| {
            scope.spawn(|| {
                begin.wait();
                assert_eq!(store.chats(1, 0).unwrap().len(), 1);
            });
            scope.spawn(|| {
                begin.wait();
                assert_eq!(store.messages(MessageQuery::default()).unwrap().len(), 1);
            });
            scope.spawn(|| {
                begin.wait();
                assert_eq!(
                    store
                        .search("fixture", MessageQuery::default())
                        .unwrap()
                        .len(),
                    1
                );
            });
        });
        println!("Three concurrent WAL reads completed");
        let book = home.join("AddressBook-v22.abcddb");
        rusqlite::Connection::open(&book).unwrap().execute_batch("
        CREATE TABLE ZABCDEMAILADDRESS(ZOWNER,ZADDRESSNORMALIZED);
        INSERT INTO ZABCDEMAILADDRESS VALUES(1,'fixture@example.org');
        CREATE VIEW ZABCDRECORD AS SELECT 1 Z_PK,'Fixture' ZFIRSTNAME,NULL ZLASTNAME,NULL ZORGANIZATION,NULL ZNICKNAME
        WHERE (WITH RECURSIVE n(x) AS (VALUES(0) UNION ALL SELECT x+1 FROM n WHERE x<20000000) SELECT max(x) FROM n)>0;").unwrap();
        let contacts = store.clone().with_address_book_paths([book]);
        let address = thread::spawn(move || {
            let start = Instant::now();
            assert_eq!(
                contacts
                    .resolve_contact_name("fixture@example.org")
                    .as_deref(),
                Some("Fixture")
            );
            println!("AddressBook scan completed in {:?}", start.elapsed());
            assert!(start.elapsed() > Duration::from_millis(3500));
        });
        // A computed view forces real SQLite work after the WAL opens.
        conn.execute_batch(
            "ALTER TABLE message RENAME TO rows;
    CREATE VIEW message AS SELECT ROWID AS ROWID, * FROM rows WHERE
    (WITH RECURSIVE n(x) AS (VALUES(0) UNION ALL SELECT x+1 FROM n WHERE x<30000000)
    SELECT max(x) FROM n)>0;",
        )
        .unwrap();
        let start = Instant::now();
        assert_eq!(store.chats(1, 0).unwrap()[0].message_count, 1);
        println!("Slow WAL read completed in {:?}", start.elapsed());
        assert!(start.elapsed() > Duration::from_secs(3));
        conn.execute_batch(
            "DROP VIEW message; ALTER TABLE rows RENAME TO message;
        ALTER TABLE chat ADD COLUMN room_name;
        ALTER TABLE message ADD COLUMN cache_has_attachments;
        ALTER TABLE message ADD COLUMN error;",
        )
        .unwrap();
        address.join().unwrap();
        contacts_burst(store);
    });
    let begin = Barrier::new(8);
    let start = Instant::now();
    thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                begin.wait();
                let error = capture_blocked_reason().unwrap();
                assert_eq!(error, CONSENT_TIMEOUT);
            });
        }
    });
    println!("Eight consent callers released in {:?}", start.elapsed());
    assert!(start.elapsed() < Duration::from_secs(2));
    tokio::runtime::Runtime::new().unwrap().block_on(live_ax());
    thread::sleep(Duration::from_secs(11));
    let start = Instant::now();
    assert_eq!(capture_blocked_reason().as_deref(), Some(CONSENT_TIMEOUT));
    assert!(start.elapsed() < Duration::from_millis(100));
    fs::write(&plist, b"late unknown").unwrap();
    fs::remove_file(&plist).unwrap();
    thread::sleep(Duration::from_millis(100));
    assert_eq!(capture_blocked_reason().as_deref(), Some(CONSENT_TIMEOUT));
    thread::sleep(Duration::from_secs(11));
    assert!(capture_blocked_reason()
        .unwrap()
        .contains(CONSENT_REQUIRED_CODE));
    fs::write(
        &plist,
        format!(
            "<plist version=\"1.0\"><dict><key>file://{}/</key><dict/></dict></plist>",
            app.display()
        ),
    )
    .unwrap();
    assert!(capture_blocked_reason()
        .unwrap()
        .contains(CONSENT_REQUIRED_CODE));
    thread::sleep(Duration::from_millis(2100));
    assert!(capture_blocked_reason().is_none());
    fs::remove_file(plist).unwrap();
    assert!(capture_blocked_reason().is_none());
    messages.join().unwrap();
    println!("Consent timeout, cooldown, missing cache and recorded latch verified");
}
#[cfg(not(target_os = "macos"))]
fn main() {
    panic!("Requires macOS 15 or newer");
}

#[cfg(target_os = "macos")]
fn contacts_burst(store: proxy_integrations::messages::MessagesStore) {
    use proxy_integrations::{
        bridge::register_swift_bridge,
        mcp::messages::{MessageApprovalHost, MessagesToolSurface},
        messages::SendRequest,
    };
    use proxy_node_server::{
        mcp_protocol::{ToolCallRequest, ToolCaller},
        mcp_server::McpToolSurface,
    };
    use std::{
        ffi::c_char,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc, Barrier,
        },
        time::{Duration, Instant},
    };
    struct NoSend;
    #[async_trait::async_trait]
    impl MessageApprovalHost for NoSend {
        async fn propose(
            self: Arc<Self>,
            _: SendRequest,
            _: ToolCaller,
            _: Option<String>,
            _: Option<String>,
        ) -> Result<serde_json::Value, String> {
            unreachable!()
        }
    }
    static RELEASE: Barrier = Barrier::new(2);
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    extern "C" fn bridge(_: *const c_char, _: *const c_char) -> *mut c_char {
        match CALLS.fetch_add(1, Ordering::SeqCst) {
            0 | 1 => std::thread::sleep(Duration::from_millis(1700)),
            3 => {
                RELEASE.wait();
            }
            _ => {}
        }
        // The bridge contract transfers a malloc-owned string to the caller.
        unsafe { libc::strdup(c"{}".as_ptr()) }
    }
    register_swift_bridge(bridge);
    let surface = Arc::new(MessagesToolSurface::new(Arc::new(NoSend)));
    let call = || {
        let surface = surface.clone();
        async move {
            let request:ToolCallRequest=serde_json::from_value(serde_json::json!({"name":"messages_find_contacts","arguments":{"query":"fixture"}})).unwrap();
            surface.handle_tool_call(&request, None, None).await
        }
    };
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let start = Instant::now();
        let first = tokio::spawn(call());
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_ne!(call().await.is_error, Some(true));
        assert_ne!(first.await.unwrap().is_error, Some(true));
        assert_ne!(call().await.is_error, Some(true));
        println!(
            "Two healthy queued lookups plus immediate follow-up in {:?}",
            start.elapsed()
        );
        let start = Instant::now();
        let burst: Vec<_> = (0..8).map(|_| tokio::spawn(call())).collect();
        for task in burst {
            let response = task.await.unwrap();
            assert_eq!(response.is_error, Some(true));
            let [proxy_node_server::mcp_protocol::ToolContent::Text { text }] =
                response.content.as_slice()
            else {
                panic!("expected one tool error")
            };
            assert_eq!(text, STORE_TIMEOUT);
        }
        println!("Eight Contacts callers released in {:?}", start.elapsed());
        assert!(start.elapsed() < Duration::from_secs(5));
        let start = Instant::now();
        assert_eq!(call().await.is_error, Some(true));
        assert!(start.elapsed() < Duration::from_millis(100));
        assert_eq!(CALLS.load(Ordering::SeqCst), 4);
        let start = Instant::now();
        assert!(store.check_access().unwrap().readable);
        println!("Chat access during stalled Contacts: {:?}", start.elapsed());
        assert!(start.elapsed() < Duration::from_millis(100));
        let delivery = std::thread::spawn(move || store_stall(store));
        RELEASE.wait();
        tokio::time::sleep(Duration::from_secs(11)).await;
        assert_ne!(call().await.is_error, Some(true));
        assert_eq!(CALLS.load(Ordering::SeqCst), 5);
        delivery.join().unwrap();
        println!("One stalled bridge call, one recovery call");
    });
}

#[cfg(target_os = "macos")]
fn store_stall(healthy: proxy_integrations::messages::MessagesStore) {
    use proxy_integrations::messages::{MessagesError, MessagesStore, SendRequest};
    use std::{
        fs,
        process::Command,
        thread,
        time::{Duration, Instant},
    };
    let path = healthy.path().with_file_name("blocked.db");
    assert!(Command::new("mkfifo")
        .arg(&path)
        .status()
        .unwrap()
        .success());
    let blocked = MessagesStore::new(&path).with_address_book_paths([]);
    let prepare = |store: &MessagesStore| {
        store.prepare_send(
            SendRequest {
                recipient: "fixture".into(),
                text: Some("synthetic".into()),
                attachment_path: None,
            },
            |_, _, _| unreachable!(),
        )
    };
    let reviewed = prepare(&healthy).unwrap();
    use sha2::{Digest, Sha256};
    let png = hex::decode(concat!(
        "89504e470d0a1a0a0000000d4948445200000001000000010804000000b51c0c02",
        "0000000b4944415478da6364f80f00010501012718e3660000000049454e44ae426082"
    ))
    .unwrap();
    let original = path.with_file_name("fixture.png");
    let snapshot = path.with_file_name("snapshot");
    let staging = path.with_file_name(".proxy-staging");
    fs::write(&original, &png).unwrap();
    let with_attachment = healthy
        .prepare_send(
            SendRequest {
                recipient: "fixture".into(),
                text: None,
                attachment_path: Some(original),
            },
            |_, _, bytes| {
                fs::write(&snapshot, bytes)?;
                Ok(hex::encode(Sha256::digest(bytes)))
            },
        )
        .unwrap();
    let digest = &with_attachment.attachment.as_ref().unwrap().reference;
    let source = Some((snapshot.as_path(), digest.as_str()));
    let timed_out = |error: MessagesError| {
        assert!(matches!(error, MessagesError::StoreTimedOut));
        assert_eq!(error.to_string(), STORE_TIMEOUT);
    };
    let start = Instant::now();
    thread::scope(|scope| {
        scope.spawn(|| timed_out(blocked.check_access().unwrap_err()));
        scope.spawn(|| {
            timed_out(
                blocked
                    .deliver_reviewed_with(&with_attachment, source, |_, _, _| unreachable!())
                    .unwrap_err(),
            )
        });
        scope.spawn(|| timed_out(prepare(&blocked).unwrap_err()));
        scope.spawn(|| {
            timed_out(
                blocked
                    .deliver_reviewed_with(&reviewed, None, |_, _, _| unreachable!())
                    .unwrap_err(),
            )
        });
    });
    assert!(!staging.try_exists().unwrap());
    println!(
        "FIFO store access, prepare and delivery rejected in {:?}",
        start.elapsed()
    );
    assert!(start.elapsed() < Duration::from_secs(5));
    let fast = || {
        let start = Instant::now();
        timed_out(healthy.check_access().unwrap_err());
        println!("Store breaker rejection {:?}", start.elapsed());
        assert!(start.elapsed() < Duration::from_millis(50));
    };
    fast();
    drop(fs::OpenOptions::new().write(true).open(&path).unwrap());
    fs::remove_file(&path).unwrap();
    rusqlite::Connection::open(healthy.path())
        .unwrap()
        .execute("VACUUM INTO ?1", [path.to_str().unwrap()])
        .unwrap();
    thread::sleep(Duration::from_millis(100));
    fast();
    thread::sleep(Duration::from_secs(11));
    assert!(blocked.check_access().unwrap().readable);
    let reviewed = prepare(&blocked).unwrap();
    let receipt=blocked.deliver_reviewed_with(&reviewed,None,|_,_,_| {
        rusqlite::Connection::open(&path).unwrap().execute_batch("INSERT INTO message(text,is_from_me) VALUES('synthetic',1); INSERT INTO chat_message_join VALUES(1,last_insert_rowid());").unwrap();
        Ok(())
    }).unwrap();
    assert!(receipt.success);
    let receipt = blocked.deliver_reviewed_with(&with_attachment, source, |_, payload, _| {
        let staged = std::path::Path::new(payload);
        assert!(staged.starts_with(&staging));
        assert_eq!(fs::read(staged).unwrap(), png);
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch("INSERT INTO message(is_from_me,cache_has_attachments) VALUES(1,1);
                          INSERT INTO chat_message_join VALUES(1,last_insert_rowid());").unwrap();
        db.execute("INSERT INTO attachment(filename,mime_type,total_bytes,transfer_state)
                    VALUES('/Library/Messages/Attachments/fixture.png','image/png',?1,5)", [png.len() as i64]).unwrap();
        db.execute("INSERT INTO message_attachment_join VALUES((SELECT MAX(ROWID) FROM message),last_insert_rowid())", []).unwrap();
        Ok(())
    }).unwrap();
    assert!(receipt.success);
    assert_eq!(receipt.attachment.unwrap().size_bytes, png.len() as u64);
    println!("No staging during stall; verified PNG staged and confirmed after recovery");
    println!("Store access, preparation and mock delivery recovered");
}

#[cfg(target_os = "macos")]
fn worker_failures() {
    use platform_macos::capture_consent::{ConsentProbeGate, ConsentState, ProbeError};
    use proxy_integrations::messages::OpenGate;
    use std::{
        sync::LazyLock,
        time::{Duration, Instant},
    };
    static STORE: LazyLock<OpenGate> = LazyLock::new(OpenGate::default);
    static CONSENT: LazyLock<ConsentProbeGate> = LazyLock::new(ConsentProbeGate::default);
    let panic =
        std::panic::catch_unwind(|| STORE.run(|| panic!("synthetic store panic"))).unwrap_err();
    assert_eq!(panic.downcast_ref::<&str>(), Some(&"synthetic store panic"));
    let start = Instant::now();
    assert_eq!(STORE.run(|| 42).unwrap(), 42);
    assert!(start.elapsed() < Duration::from_millis(50));
    println!("Store recovered from panic in {:?}", start.elapsed());
    assert_eq!(
        CONSENT.check(|| panic!("synthetic consent panic")),
        Err(ProbeError::WorkerPanicked)
    );
    let start = Instant::now();
    assert_eq!(
        CONSENT.check(|| ConsentState::Missing),
        Ok(ConsentState::Missing)
    );
    assert!(start.elapsed() < Duration::from_millis(50));
    println!("Consent recovered from panic in {:?}", start.elapsed());
}

#[cfg(target_os = "macos")]
async fn live_ax() {
    use serde_json::json;
    use std::time::{Duration, Instant};
    let tools = platform_macos::register_tools();
    let list = tools
        .invoke("list_windows", json!({"on_screen_only": true}))
        .await;
    let data = list.structured_content.expect("window list unavailable");
    let windows = data["windows"].as_array().expect("window list required");
    for window in windows.iter().take(5) {
        let args = json!({
            "pid": window["pid"],
            "window_id": window["window_id"],
            "max_elements": 12,
            "timeout_ms": 800,
            "include_screenshot": true,
            "include_accessibility_tree": true
        });
        let start = Instant::now();
        let response = tools.invoke("get_window_state", args).await;
        let elapsed = start.elapsed();
        if response.is_error == Some(true) {
            continue;
        }
        let Some(state) = response.structured_content else {
            continue;
        };
        let count = state["element_count"].as_u64().unwrap_or_default();
        if count == 0 {
            continue;
        }
        assert!(state["tree_markdown"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty()));
        assert!(elapsed < Duration::from_secs(2));
        assert_eq!(state["screenshot_frame_valid"], false);
        assert_eq!(state["screenshot_error"]["code"], "px_capture_unavailable");
        assert_eq!(state["screenshot_error"]["reason"], CONSENT_TIMEOUT);
        println!("Live get_window_state: {count} AX nodes in {elapsed:?}, exact px_capture_unavailable reason verified");
        return;
    }
    panic!("No accessible on-screen window returned a live AX tree");
}
