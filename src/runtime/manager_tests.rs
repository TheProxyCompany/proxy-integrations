use super::*;

#[test]
fn oauth_account_connection_rolls_back_account_grant_and_integration_writes() {
    let conn = Connection::open_in_memory().expect("open in-memory db");
    conn.execute_batch("PRAGMA foreign_keys = ON;")
        .expect("enable foreign keys");
    let manager = IntegrationManager::new(&conn);
    manager.init_schema().expect("init integration schema");
    let mail = manager
        .ensure_builtin_mail_mcp(None)
        .expect("seed mail integration");
    conn.execute(
        "UPDATE integrations SET status = 'pending', credential_key = ?1, oauth_expires_at = ?2, oauth_state = ?3 WHERE id = ?4",
        params![
            "generic-mail-credential",
            "generic-mail-expiry",
            "mail-pending-state",
            mail.id,
        ],
    )
    .expect("seed mail OAuth state");

    let account = OAuthAccountIdentity {
        provider: "google".to_string(),
        provider_account_id: "rollback-subject".to_string(),
        email: "rollback@example.com".to_string(),
        display_name: None,
        avatar_url: None,
    };
    let credential_key =
        cloud_account_credential_key(&account.provider, &account.provider_account_id);

    let error = manager
        .mark_oauth_connected_with_account(
            &mail.id,
            &credential_key,
            Some("2026-05-25T12:00:00Z"),
            Some(&account),
            &[mail.id.clone(), "missing-integration".to_string()],
            &[],
        )
        .expect_err("missing grant integration should fail");
    assert!(error.to_string().contains("cloud account grant"));

    let account_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM cloud_accounts", [], |row| row.get(0))
        .expect("count rolled-back accounts");
    let grant_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM cloud_account_grants", [], |row| {
            row.get(0)
        })
        .expect("count rolled-back grants");
    assert_eq!(account_count, 0);
    assert_eq!(grant_count, 0);

    let integration_state: (String, Option<String>, Option<String>, Option<String>) = conn
        .query_row(
            "SELECT status, credential_key, oauth_expires_at, oauth_state FROM integrations WHERE id = ?1",
            params![mail.id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("load rolled-back integration");
    assert_eq!(integration_state.0, "pending");
    assert_eq!(
        integration_state.1.as_deref(),
        Some("generic-mail-credential")
    );
    assert_eq!(integration_state.2.as_deref(), Some("generic-mail-expiry"));
    assert_eq!(integration_state.3.as_deref(), Some("mail-pending-state"));
}

fn open_wal_connection(path: &std::path::Path) -> Connection {
    let conn = Connection::open(path).expect("open wal db");
    conn.execute_batch(
        "PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;",
    )
    .expect("configure wal db");
    conn
}

#[test]
fn mark_oauth_connected_with_account_waits_for_concurrent_wal_writer_without_busy_snapshot() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("oauth_wal.db");
    let writer = open_wal_connection(&db_path);
    let setup_manager = IntegrationManager::new(&writer);
    setup_manager.init_schema().expect("init schema");
    let mail = setup_manager
        .ensure_builtin_mail_mcp(None)
        .expect("seed mail integration");
    writer
        .execute_batch("CREATE TABLE concurrent_probe (id INTEGER PRIMARY KEY, val TEXT);")
        .expect("create probe table");

    // Hold an active IMMEDIATE write transaction on `writer` so a DEFERRED
    // reader-then-writer on `reader_writer` would capture a stale snapshot
    // and fail with SQLITE_BUSY_SNAPSHOT when upgrading to INSERT.
    writer
        .execute_batch("BEGIN IMMEDIATE; INSERT INTO concurrent_probe (val) VALUES ('before');")
        .expect("begin concurrent writer");

    let db_path_clone = db_path.clone();
    let mail_id = mail.id.clone();
    let handle = std::thread::spawn(move || {
        let conn = open_wal_connection(&db_path_clone);
        let manager = IntegrationManager::new(&conn);
        let account = OAuthAccountIdentity {
            provider: "google".to_string(),
            provider_account_id: "wal-subject".to_string(),
            email: "wal@example.com".to_string(),
            display_name: None,
            avatar_url: None,
        };
        let credential_key =
            cloud_account_credential_key(&account.provider, &account.provider_account_id);
        manager.mark_oauth_connected_with_account(
            &mail_id,
            &credential_key,
            Some("2026-12-20T18:00:00Z"),
            Some(&account),
            std::slice::from_ref(&mail_id),
            &["https://www.googleapis.com/auth/calendar.readonly".to_string()],
        )
    });

    // Give the spawned thread time to enter its transaction before committing.
    std::thread::sleep(std::time::Duration::from_millis(120));
    writer
        .execute_batch("COMMIT;")
        .expect("commit concurrent writer");

    handle
        .join()
        .expect("join oauth worker")
        .expect("mark_oauth_connected_with_account should wait on BEGIN IMMEDIATE instead of failing with SQLITE_BUSY_SNAPSHOT");

    let accounts = setup_manager
        .get_cloud_accounts(Some("google"))
        .expect("read google accounts");
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].email, "wal@example.com");
}

#[test]
fn disconnect_cloud_account_waits_for_concurrent_wal_writer_without_busy_snapshot() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("disconnect_wal.db");
    let writer = open_wal_connection(&db_path);
    let setup_manager = IntegrationManager::new(&writer);
    setup_manager.init_schema().expect("init schema");
    let mail = setup_manager
        .ensure_builtin_mail_mcp(None)
        .expect("seed mail integration");
    let account = OAuthAccountIdentity {
        provider: "google".to_string(),
        provider_account_id: "disconnect-subject".to_string(),
        email: "disconnect@example.com".to_string(),
        display_name: None,
        avatar_url: None,
    };
    let credential_key =
        cloud_account_credential_key(&account.provider, &account.provider_account_id);
    setup_manager
        .mark_oauth_connected_with_account(
            &mail.id,
            &credential_key,
            Some("2026-12-20T18:00:00Z"),
            Some(&account),
            std::slice::from_ref(&mail.id),
            &[],
        )
        .expect("seed connected account");
    let account_id = setup_manager
        .get_cloud_accounts(Some("google"))
        .expect("list accounts")[0]
        .id
        .clone();
    writer
        .execute_batch("CREATE TABLE concurrent_probe (id INTEGER PRIMARY KEY, val TEXT);")
        .expect("create probe table");

    writer
        .execute_batch("BEGIN IMMEDIATE; INSERT INTO concurrent_probe (val) VALUES ('before');")
        .expect("begin concurrent writer");

    let db_path_clone = db_path.clone();
    let account_id_clone = account_id.clone();
    let handle = std::thread::spawn(move || {
        let conn = open_wal_connection(&db_path_clone);
        let manager = IntegrationManager::new(&conn);
        manager.disconnect_cloud_account(&account_id_clone)
    });

    std::thread::sleep(std::time::Duration::from_millis(120));
    writer
        .execute_batch("COMMIT;")
        .expect("commit concurrent writer");

    let returned_key = handle
        .join()
        .expect("join disconnect worker")
        .expect("disconnect_cloud_account should wait on BEGIN IMMEDIATE instead of failing with SQLITE_BUSY_SNAPSHOT");
    assert_eq!(returned_key, credential_key);
    assert!(setup_manager
        .get_cloud_accounts(Some("google"))
        .expect("list accounts after disconnect")
        .is_empty());
}
