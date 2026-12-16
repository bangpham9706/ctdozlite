use rusqlite::Connection;
use serde_json::json;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;
use zalo_rust::api_mcp::{
    handle_mcp_request, handle_mcp_request_bound, handle_rest_request, read_http_request,
    run_local_http_server,
};
use zalo_rust::session::{LoginInfo, Session};
use zalo_rust::store::{self, MessageStore, StoredMessage, StoredThread};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// Restores an environment variable when dropped, including on test panic.
struct EnvVarGuard {
    key: &'static str,
    previous: Option<String>,
}

impl EnvVarGuard {
    fn unset(key: &'static str) -> Self {
        let previous = std::env::var(key).ok();
        std::env::remove_var(key);
        Self { key, previous }
    }

    fn set(key: &'static str, value: &str) -> Self {
        let previous = std::env::var(key).ok();
        std::env::set_var(key, value);
        Self { key, previous }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        match &self.previous {
            Some(value) => std::env::set_var(self.key, value),
            None => std::env::remove_var(self.key),
        }
    }
}

#[tokio::test]
async fn local_http_requires_an_api_token_before_listening() {
    let _env_guard = EnvVarGuard::unset("CTDOZLITE_API_TOKEN");
    // Point the file fallback at an absent path so a real user token file on
    // this machine cannot satisfy the server.
    let absent = std::env::temp_dir().join(format!(
        "ctdo-api-token-absent-{}-{}",
        std::process::id(),
        NEXT_DIR.fetch_add(1, Ordering::Relaxed)
    ));
    let _file_guard = EnvVarGuard::set("CTDOZLITE_API_TOKEN_FILE", &absent.to_string_lossy());
    let session = Arc::new(Mutex::new(Session::new(false, false, false).unwrap()));
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        run_local_http_server(session, 0, String::new()),
    )
    .await
    .expect("tokenless server must exit before listening")
    .unwrap_err();
    assert!(error.to_string().contains("CTDOZLITE_API_TOKEN"));
}

struct TempCwdGuard {
    original: PathBuf,
    temp_dir: PathBuf,
}

impl TempCwdGuard {
    fn new() -> Self {
        let original = std::env::current_dir().unwrap();
        let temp_dir = std::env::temp_dir().join(format!(
            "ctdo-api-mcp-test-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&temp_dir).unwrap();
        std::env::set_current_dir(&temp_dir).unwrap();
        Self { original, temp_dir }
    }
}

impl Drop for TempCwdGuard {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.original);
        let _ = fs::remove_dir_all(&self.temp_dir);
    }
}

fn seed_account_message(uin: &str, thread_id: &str, msg_id: &str, text: &str) {
    let db_path = store::db_path_for_account(uin);
    let mut store = MessageStore::open(&db_path).unwrap();
    store
        .upsert_thread(&StoredThread {
            thread_id: thread_id.into(),
            name: format!("Thread {thread_id}"),
            is_group: false,
            last_ts: 1_795_000_000_000,
            ..Default::default()
        })
        .unwrap();
    store
        .upsert_message(&StoredMessage {
            msg_id: msg_id.into(),
            thread_id: thread_id.into(),
            sender_id: "sender_1".into(),
            sender_name: "Alice".into(),
            text: text.into(),
            msg_type: "text".into(),
            ts: 1_795_000_000_000,
            is_outgoing: false,
            raw_json: "{}".into(),
        })
        .unwrap();
}

fn set_logged_in(session: &mut Session, uin: &str, display_name: &str) {
    session.login = Some(LoginInfo {
        uin: uin.into(),
        display_name: display_name.into(),
        zpw_sek: format!("sek_{uin}"),
        ..Default::default()
    });
    session.zpw_sek = Some(format!("sek_{uin}"));
}

#[tokio::test]
async fn dynamic_rest_and_mcp_track_account_switches_and_logout_isolation() {
    let guard = TempCwdGuard::new();

    let mut base_session = Session::new(false, false, false).unwrap();
    set_logged_in(&mut base_session, "acc_1", "Account One");
    let session = Arc::new(Mutex::new(base_session));

    seed_account_message("acc_1", "t_shared", "m_1", "hello from acc_1");
    seed_account_message("acc_2", "t_shared", "m_2", "hello from acc_2");

    let (status_code, status_body) =
        handle_rest_request(&session, "GET", "/api/v1/status", "", "").await;
    assert_eq!(status_code, 200);
    assert_eq!(status_body["logged_in"], true);
    assert_eq!(status_body["uin"], "acc_1");
    assert_eq!(status_body["display_name"], "Account One");
    assert_eq!(status_body["threads_in_db"], 1);
    assert_eq!(status_body["pending_scheduled"], 0);

    let sched_req_1 = json!({
        "to_id": "t_shared",
        "thread_name": "Thread One",
        "text": "scheduled for acc_1",
        "when": "+15m"
    })
    .to_string();
    let (code, body) =
        handle_rest_request(&session, "POST", "/api/v1/messages/schedule", &sched_req_1, "").await;
    assert_eq!(code, 200);
    assert_eq!(body["ok"], true);
    assert_eq!(body["scheduled"]["text"], "scheduled for acc_1");

    let (code, body) = handle_rest_request(&session, "GET", "/api/v1/scheduled", "", "").await;
    assert_eq!(code, 200);
    assert_eq!(body["scheduled"].as_array().unwrap().len(), 1);
    assert_eq!(body["scheduled"][0]["text"], "scheduled for acc_1");

    let (code, body) =
        handle_rest_request(&session, "GET", "/api/v1/threads/t_shared/messages", "", "").await;
    assert_eq!(code, 200);
    let msgs_1 = body["messages"].as_array().unwrap();
    assert_eq!(msgs_1.len(), 1);
    assert_eq!(msgs_1[0]["text"], "hello from acc_1");

    {
        let mut s = session.lock().await;
        set_logged_in(&mut s, "acc_2", "Account Two");
    }

    let (code, body) = handle_rest_request(&session, "GET", "/api/v1/status", "", "").await;
    assert_eq!(code, 200);
    assert_eq!(body["logged_in"], true);
    assert_eq!(body["uin"], "acc_2");
    assert_eq!(body["display_name"], "Account Two");
    assert_eq!(body["threads_in_db"], 1);
    assert_eq!(body["pending_scheduled"], 0);

    let (code, body) = handle_rest_request(&session, "GET", "/api/v1/scheduled", "", "").await;
    assert_eq!(code, 200);
    assert!(body["scheduled"].as_array().unwrap().is_empty());

    let (code, body) =
        handle_rest_request(&session, "GET", "/api/v1/threads/t_shared/messages", "", "").await;
    assert_eq!(code, 200);
    let msgs_2 = body["messages"].as_array().unwrap();
    assert_eq!(msgs_2.len(), 1);
    assert_eq!(msgs_2[0]["text"], "hello from acc_2");

    let sched_req_2 = json!({
        "to_id": "t_shared",
        "thread_name": "Thread Two",
        "text": "scheduled for acc_2",
        "when": "+15m"
    })
    .to_string();
    let (code, body) =
        handle_rest_request(&session, "POST", "/api/v1/messages/schedule", &sched_req_2, "").await;
    assert_eq!(code, 200);
    assert_eq!(body["scheduled"]["text"], "scheduled for acc_2");

    let (code, body) = handle_rest_request(&session, "GET", "/api/v1/scheduled", "", "").await;
    assert_eq!(code, 200);
    assert_eq!(body["scheduled"].as_array().unwrap().len(), 1);
    assert_eq!(body["scheduled"][0]["text"], "scheduled for acc_2");

    {
        let mut s = session.lock().await;
        s.login = None;
        s.zpw_sek = None;
    }

    let (code, body) = handle_rest_request(&session, "GET", "/api/v1/status", "", "").await;
    assert_eq!(code, 200);
    assert_eq!(body["logged_in"], false);
    assert_eq!(body["uin"], "");
    assert_eq!(body["threads_in_db"], 0);
    assert_eq!(body["pending_scheduled"], 0);

    let (code, body) = handle_rest_request(&session, "GET", "/api/v1/scheduled", "", "").await;
    assert_eq!(code, 200);
    assert!(body["scheduled"].as_array().unwrap().is_empty());

    let (code, body) =
        handle_rest_request(&session, "GET", "/api/v1/threads/t_shared/messages", "", "").await;
    assert_eq!(code, 200);
    assert!(body["messages"].as_array().unwrap().is_empty());

    let (code, body) = handle_rest_request(&session, "GET", "/api/v1/threads", "", "").await;
    assert_eq!(code, 200);
    assert!(body["threads"].as_array().unwrap().is_empty());

    let (code, body) =
        handle_rest_request(&session, "GET", "/api/v1/search?q=hello", "", "").await;
    assert_eq!(code, 200);
    assert!(body["results"].as_array().unwrap().is_empty());

    let (code, body) = handle_rest_request(&session, "GET", "/api/v1/export", "", "").await;
    assert_eq!(code, 200);
    assert!(body["threads"].as_array().unwrap().is_empty());
    assert!(body["scheduled_messages"].as_array().unwrap().is_empty());

    let (code, body) =
        handle_rest_request(&session, "POST", "/api/v1/messages/schedule", &sched_req_1, "").await;
    assert_eq!(code, 400);
    assert_eq!(body["error"], "Chưa đăng nhập phiên Zalo");

    let (code, body) = handle_rest_request(&session, "DELETE", "/api/v1/scheduled/1", "", "").await;
    assert_eq!(code, 400);
    assert_eq!(body["error"], "Chưa đăng nhập phiên Zalo");

    let mcp_threads = handle_mcp_request(
        &session,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "resources/read",
            "params": { "uri": "zalo://threads" }
        }),
        "",
    )
    .await
    .unwrap();
    assert_eq!(mcp_threads["result"]["contents"][0]["text"], "[]");

    let mcp_privacy = handle_mcp_request(
        &session,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "zalo_privacy",
                "arguments": { "action": "status", "thread_id": "t_shared" }
            }
        }),
        "",
    )
    .await
    .unwrap();
    assert_eq!(mcp_privacy["result"]["isError"], true);
    assert!(mcp_privacy["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("Chưa đăng nhập phiên Zalo"));

    assert!(!guard.temp_dir.join("zalo_history.db").exists());

    let explicit_db = guard.temp_dir.join("explicit_cli.db");
    let explicit_db_str = explicit_db.to_str().unwrap();
    let (code, body) = handle_rest_request(
        &session,
        "POST",
        "/api/v1/messages/schedule",
        &sched_req_1,
        explicit_db_str,
    )
    .await;
    assert_eq!(code, 200);
    assert_eq!(body["scheduled"]["text"], "scheduled for acc_1");
    assert!(explicit_db.exists());
}

#[tokio::test]
async fn send_uses_session_and_thread_validation_with_a_bound_history() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history.db");
    let db = path.to_str().unwrap();
    MessageStore::open(db)
        .unwrap()
        .ensure_profile_owner("owner-1")
        .unwrap();
    let session = Arc::new(Mutex::new(Session::new(false, false, false).unwrap()));
    let send_args = json!({"to_id": "thread-1", "text": "test message"});
    let (status, response) = handle_rest_request(
        &session,
        "POST",
        "/api/v1/messages/send",
        &send_args.to_string(),
        db,
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(response["error"], "chưa đăng nhập");

    let send = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": "zalo_send_message", "arguments": send_args }
    });
    let response = handle_mcp_request(&session, &send, db).await.unwrap();
    assert_eq!(response["result"]["isError"], true);

    set_logged_in(&mut *session.lock().await, "other-1", "Another account");
    let response = handle_mcp_request_bound(&session, &send, db, &Some("other-thread".into()))
        .await
        .unwrap();
    assert_eq!(response["result"]["isError"], true);
    assert!(response["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("wrong_thread"));
}

#[tokio::test]
async fn configured_history_requires_its_owner() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history.db");
    let db = path.to_str().unwrap();
    let mut history = MessageStore::open(db).unwrap();
    history.ensure_profile_owner("owner-1").unwrap();
    history
        .upsert_thread(&StoredThread {
            thread_id: "thread-1".into(),
            name: "Owner thread".into(),
            ..Default::default()
        })
        .unwrap();
    let journal_mode: String = history
        .conn
        .query_row("PRAGMA journal_mode = DELETE", [], |row| row.get(0))
        .unwrap();
    assert_eq!(journal_mode, "delete");
    drop(history);
    let session = Arc::new(Mutex::new(Session::new(false, false, false).unwrap()));
    for path in [
        "/api/v1/status",
        "/api/v1/threads",
        "/api/v1/threads/thread-1/messages",
        "/api/v1/search?q=test",
        "/api/v1/scheduled",
        "/api/v1/export",
    ] {
        let (status, _) = handle_rest_request(&session, "GET", path, "", db).await;
        assert_eq!(status, 403, "{path}");
    }

    let read = json!({
        "jsonrpc": "2.0", "id": 2, "method": "resources/read",
        "params": { "uri": "zalo://threads" }
    });
    let response = handle_mcp_request(&session, &read, db).await.unwrap();
    assert_eq!(response["error"]["code"], -32000);
    let (status, response) =
        handle_rest_request(&session, "POST", "/api/v1/mcp", &read.to_string(), db).await;
    assert_eq!(status, 403);
    assert_eq!(response["jsonrpc"], "2.0");
    assert_eq!(response["id"], 2);
    assert_eq!(response["error"]["code"], -32000);

    set_logged_in(&mut *session.lock().await, "other-1", "Another account");
    let response = handle_mcp_request(&session, &read, db).await.unwrap();
    assert_eq!(response["error"]["code"], -32000);

    let journal_mode: String = Connection::open(db)
        .unwrap()
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .unwrap();
    assert_eq!(journal_mode, "delete");

    set_logged_in(&mut *session.lock().await, "owner-1", "Profile owner");
    let (status, response) = handle_rest_request(&session, "GET", "/api/v1/status", "", db).await;
    assert_eq!(status, 200);
    assert_eq!(response["threads_in_db"], 1);
    let journal_mode: String = Connection::open(db)
        .unwrap()
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .unwrap();
    assert_eq!(journal_mode, "wal");
}

#[tokio::test]
async fn configured_scheduled_database_open_failure_is_operational() {
    let dir = tempfile::tempdir().unwrap();
    let session = Arc::new(Mutex::new(Session::new(false, false, false).unwrap()));
    let (status, response) = handle_rest_request(
        &session,
        "GET",
        "/api/v1/scheduled",
        "",
        dir.path().to_str().unwrap(),
    )
    .await;
    assert_eq!(status, 500);
    assert_eq!(response["ok"], false);
    assert!(response["error"].as_str().unwrap().contains("database"));
}

#[tokio::test]
async fn scheduled_reads_leave_schema_uninitialized() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history.db");
    let db = path.to_str().unwrap();
    assert!(zalo_rust::scheduler::list_pending_scheduled(db, None)
        .unwrap()
        .is_empty());

    let session = Arc::new(Mutex::new(Session::new(false, false, false).unwrap()));
    let (status, response) = handle_rest_request(
        &session,
        "GET",
        "/api/v1/scheduled?thread_id=thread-1",
        "",
        db,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(response["scheduled"], json!([]));

    let scheduled_table_exists: bool = Connection::open(path)
        .unwrap()
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'scheduled_messages')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!scheduled_table_exists);
}

#[tokio::test]
async fn read_http_request_reassembles_split_header_and_chunked_body_writes() {
    let body = r#"{"rules":[{"id":"verify-rule-1","keyword":"ping"}]}"#;
    let head = format!(
        "POST /api/v1/autoreply HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    let (mut client, mut server) = tokio::io::duplex(256);
    let writer = tokio::spawn(async move {
        client.write_all(head.as_bytes()).await.unwrap();
        client.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(15)).await;
        let mid = body.len() / 2;
        client.write_all(&body.as_bytes()[..mid]).await.unwrap();
        client.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(15)).await;
        client.write_all(&body.as_bytes()[mid..]).await.unwrap();
        client.flush().await.unwrap();
    });

    let (parsed_head, parsed_body) = read_http_request(&mut server).await.unwrap();
    writer.await.unwrap();
    assert!(parsed_head.starts_with("POST /api/v1/autoreply HTTP/1.1"));
    assert_eq!(parsed_body, body);
}

#[tokio::test]
async fn read_http_request_rejects_oversized_and_malformed_content_length() {
    let (mut client, mut server) = tokio::io::duplex(256);
    client
        .write_all(b"POST /api/v1/autoreply HTTP/1.1\r\nContent-Length: 999999\r\n\r\n")
        .await
        .unwrap();
    drop(client);
    assert_eq!(read_http_request(&mut server).await.unwrap_err().0, 413);

    let (mut client2, mut server2) = tokio::io::duplex(256);
    client2
        .write_all(b"POST /api/v1/autoreply HTTP/1.1\r\nContent-Length: nope\r\n\r\n")
        .await
        .unwrap();
    drop(client2);
    assert_eq!(read_http_request(&mut server2).await.unwrap_err().0, 400);
}

#[tokio::test]
async fn read_http_request_rejects_truncated_head_on_eof() {
    let (mut client, mut server) = tokio::io::duplex(256);
    client
        .write_all(b"GET /api/v1/status HTTP/1.1\r\nHost: 127.0")
        .await
        .unwrap();
    drop(client);
    assert_eq!(read_http_request(&mut server).await.unwrap_err().0, 400);
}

#[tokio::test]
async fn configured_history_denies_scheduled_writes_from_another_account() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history.db");
    let db = path.to_str().unwrap();
    MessageStore::open(db)
        .unwrap()
        .ensure_profile_owner("owner-1")
        .unwrap();
    let session = Arc::new(Mutex::new(Session::new(false, false, false).unwrap()));
    set_logged_in(&mut *session.lock().await, "other-1", "Another account");
    let request = json!({
        "to_id": "thread-1",
        "text": "hen gio",
        "when": "+15m"
    })
    .to_string();
    let (status, response) = handle_rest_request(
        &session,
        "POST",
        "/api/v1/messages/schedule",
        &request,
        db,
    )
    .await;
    assert_eq!(status, 403);
    assert_eq!(
        response["error"],
        "Hồ sơ dữ liệu thuộc tài khoản khác hoặc chưa đăng nhập"
    );
}

#[tokio::test]
async fn configured_history_denies_mcp_privacy_writes_from_another_account() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history.db");
    let db = path.to_str().unwrap();
    MessageStore::open(db)
        .unwrap()
        .ensure_profile_owner("owner-1")
        .unwrap();
    let session = Arc::new(Mutex::new(Session::new(false, false, false).unwrap()));
    set_logged_in(&mut *session.lock().await, "other-1", "Another account");
    let request = json!({
        "jsonrpc": "2.0",
        "id": 21,
        "method": "tools/call",
        "params": {
            "name": "zalo_privacy",
            "arguments": { "action": "on", "thread_id": "thread-1" }
        }
    });
    let response = handle_mcp_request(&session, &request, db).await.unwrap();
    assert_eq!(response["id"], 21);
    assert_eq!(response["error"]["code"], -32000);
    assert_eq!(
        response["error"]["message"],
        "Hồ sơ dữ liệu thuộc tài khoản khác hoặc chưa đăng nhập"
    );
}
