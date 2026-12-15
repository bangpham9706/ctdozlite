//! MCP protocol, resources and auto-reply regression tests adapted from the
//! upstream MCP server work onto the current public `api_mcp` API.

use std::path::PathBuf;

use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::Mutex;

use zalo_rust::api_mcp::{
    handle_mcp_request, handle_rest_request, match_autoreply_rule, save_autoreply_rules,
    AutoReplyRule,
};
use zalo_rust::session::Session;
use zalo_rust::store::{MessageStore, StoredMessage, StoredThread};

fn test_session() -> Arc<Mutex<Session>> {
    Arc::new(Mutex::new(Session::new(false, false, false).unwrap()))
}

fn temp_db(dir: &tempfile::TempDir) -> String {
    dir.path().join("history.db").display().to_string()
}

async fn call_mcp(session: &Arc<Mutex<Session>>, req: Value, db: &str) -> Value {
    handle_mcp_request(session, &req, db)
        .await
        .expect("request with an id must get a response")
}

fn seed_store(db_path: &str) {
    let mut store = MessageStore::open(db_path).expect("open seeded db");
    store
        .upsert_thread(&StoredThread {
            thread_id: "u1".into(),
            name: "Nguyễn Văn An".into(),
            is_group: false,
            last_ts: 1_700_000_003_000,
            ..Default::default()
        })
        .unwrap();
    store
        .upsert_thread(&StoredThread {
            thread_id: "u2".into(),
            name: "Trần Thị Bình".into(),
            is_group: false,
            last_ts: 1_700_000_004_000,
            ..Default::default()
        })
        .unwrap();
    for msg in [
        StoredMessage {
            msg_id: "m1".into(),
            thread_id: "u1".into(),
            sender_id: "u1".into(),
            sender_name: "An".into(),
            text: "Gửi báo cáo tiến độ quý này nhé".into(),
            msg_type: "chat.text".into(),
            ts: 1_700_000_001_000,
            is_outgoing: false,
            raw_json: "{}".into(),
        },
        StoredMessage {
            msg_id: "m2".into(),
            thread_id: "u1".into(),
            sender_id: "0".into(),
            sender_name: "Tôi".into(),
            text: "[Tập tin] bao_cao_quy_4.pdf".into(),
            msg_type: "chat.file".into(),
            ts: 1_700_000_002_000,
            is_outgoing: true,
            raw_json: json!({
                "href": "https://cdn.example.invalid/bao_cao_quy_4.pdf",
                "title": "bao_cao_quy_4.pdf"
            })
            .to_string(),
        },
        StoredMessage {
            msg_id: "m3".into(),
            thread_id: "u2".into(),
            sender_id: "u2".into(),
            sender_name: "Bình".into(),
            text: "Tin nhắn bí mật của u2".into(),
            msg_type: "chat.text".into(),
            ts: 1_700_000_004_000,
            is_outgoing: false,
            raw_json: "{}".into(),
        },
    ] {
        store.upsert_message(&msg).unwrap();
    }
}

/// Restores the process working directory when dropped: autoreply rules are
/// stored in a file relative to the current directory.
struct TempCwd {
    original: PathBuf,
    _dir: tempfile::TempDir,
}

impl TempCwd {
    fn new() -> Self {
        let original = std::env::current_dir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::env::set_current_dir(dir.path()).unwrap();
        Self {
            original,
            _dir: dir,
        }
    }
}

impl Drop for TempCwd {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.original);
    }
}

#[test]
fn autoreply_rules_match_contains_exact_prefix_and_scope() {
    let rules = vec![
        AutoReplyRule {
            id: "r1".into(),
            keyword: "giá".into(),
            match_mode: "contains".into(),
            reply_text: "Bạn chờ chút nhé".into(),
            enabled: true,
            scope: "direct".into(),
        },
        AutoReplyRule {
            id: "r2".into(),
            keyword: "ping".into(),
            match_mode: "exact".into(),
            reply_text: "pong".into(),
            enabled: true,
            scope: "group".into(),
        },
        AutoReplyRule {
            id: "r3".into(),
            keyword: "/help".into(),
            match_mode: "prefix".into(),
            reply_text: "Danh sách lệnh".into(),
            enabled: true,
            scope: "all".into(),
        },
    ];
    assert_eq!(
        match_autoreply_rule(&rules, "Cho mình hỏi giá sản phẩm", false).map(|r| r.id),
        Some("r1".into())
    );
    assert!(match_autoreply_rule(&rules, "Cho mình hỏi giá", true).is_none());
    assert_eq!(
        match_autoreply_rule(&rules, "PING", true).map(|r| r.id),
        Some("r2".into())
    );
    assert_eq!(
        match_autoreply_rule(&rules, "/help bao cao", true).map(|r| r.id),
        Some("r3".into())
    );
}

#[tokio::test]
async fn mcp_initialize_reports_legacy_protocol_and_capabilities() {
    let dir = tempfile::tempdir().unwrap();
    let session = test_session();
    let response = call_mcp(
        &session,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2025-03-26" }
        }),
        &temp_db(&dir),
    )
    .await;

    assert_eq!(response["id"], 1);
    // Legacy clients stay on the pinned protocol version.
    assert_eq!(response["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(response["result"]["serverInfo"]["name"], "ctdozlite-mcp");
    assert_eq!(response["result"]["capabilities"]["tools"]["listChanged"], false);
    assert_eq!(
        response["result"]["capabilities"]["resources"]["listChanged"],
        false
    );
}

#[tokio::test]
async fn mcp_notification_returns_none_when_id_omitted() {
    let dir = tempfile::tempdir().unwrap();
    let session = test_session();
    let response = handle_mcp_request(
        &session,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        &temp_db(&dir),
    )
    .await;
    assert!(response.is_none());
}

#[tokio::test]
async fn mcp_ping_returns_empty_object_when_requested() {
    let dir = tempfile::tempdir().unwrap();
    let session = test_session();
    let response = call_mcp(
        &session,
        json!({ "jsonrpc": "2.0", "id": 3, "method": "ping" }),
        &temp_db(&dir),
    )
    .await;
    assert_eq!(response["result"], json!({}));
}

#[tokio::test]
async fn mcp_tools_list_keeps_the_legacy_catalog() {
    let dir = tempfile::tempdir().unwrap();
    let session = test_session();
    let response = call_mcp(
        &session,
        json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/list" }),
        &temp_db(&dir),
    )
    .await;
    let tools = response["result"]["tools"].as_array().unwrap();
    for name in [
        "zalo_status",
        "zalo_list_threads",
        "zalo_get_messages",
        "zalo_search_messages",
        "zalo_send_message",
        "zalo_schedule_message",
        "zalo_privacy",
        "zalo_configure_autoreply",
    ] {
        assert!(
            tools.iter().any(|tool| tool["name"] == name),
            "{name} must stay in tools/list"
        );
    }
    let privacy = tools
        .iter()
        .find(|tool| tool["name"] == "zalo_privacy")
        .unwrap();
    assert_eq!(privacy["inputSchema"]["type"], "object");
    assert!(privacy["inputSchema"]["properties"]["thread_id"].is_object());
}

#[tokio::test]
async fn mcp_resources_list_and_read_serve_static_uris() {
    let dir = tempfile::tempdir().unwrap();
    let db = temp_db(&dir);
    let session = test_session();

    let (status, _) = handle_rest_request(
        &session,
        "POST",
        "/api/v1/messages/schedule",
        &json!({
            "to_id": "u1",
            "thread_name": "Nguyễn Văn An",
            "text": "Nhắc họp",
            "when": "+15m"
        })
        .to_string(),
        &db,
    )
    .await;
    assert_eq!(status, 200);

    let list = call_mcp(
        &session,
        json!({ "jsonrpc": "2.0", "id": 5, "method": "resources/list" }),
        &db,
    )
    .await;
    let uris: Vec<&str> = list["result"]["resources"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|resource| resource["uri"].as_str())
        .collect();
    for uri in ["zalo://threads", "zalo://scheduled", "zalo://autoreply"] {
        assert!(uris.contains(&uri), "{uri} must stay listed");
    }

    let scheduled = call_mcp(
        &session,
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "resources/read",
            "params": { "uri": "zalo://scheduled" }
        }),
        &db,
    )
    .await;
    let text = scheduled["result"]["contents"][0]["text"].as_str().unwrap();
    let parsed: Value = serde_json::from_str(text).unwrap();
    let rows = parsed.as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["text"], "Nhắc họp");
    assert_eq!(rows[0]["thread_id"], "u1");

    let threads = call_mcp(
        &session,
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "resources/read",
            "params": { "uri": "zalo://threads" }
        }),
        &db,
    )
    .await;
    let text = threads["result"]["contents"][0]["text"].as_str().unwrap();
    let parsed: Value = serde_json::from_str(text).unwrap();
    assert!(parsed.as_array().unwrap().is_empty());

    let unknown = call_mcp(
        &session,
        json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "resources/read",
            "params": { "uri": "zalo://khong-ton-tai" }
        }),
        &db,
    )
    .await;
    let text = unknown["result"]["contents"][0]["text"].as_str().unwrap();
    assert!(text.contains("Unknown resource URI"));
}

#[tokio::test]
async fn mcp_autoreply_resource_and_tool_share_the_rules_file() {
    let cwd = TempCwd::new();
    let dir = tempfile::tempdir().unwrap();
    let session = test_session();

    save_autoreply_rules(&[AutoReplyRule {
        id: "rule_1".into(),
        keyword: "giá".into(),
        match_mode: "contains".into(),
        reply_text: "Bạn chờ chút nhé".into(),
        enabled: true,
        scope: "all".into(),
    }])
    .unwrap();

    let resource = call_mcp(
        &session,
        json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "resources/read",
            "params": { "uri": "zalo://autoreply" }
        }),
        &temp_db(&dir),
    )
    .await;
    let text = resource["result"]["contents"][0]["text"].as_str().unwrap();
    let parsed: Value = serde_json::from_str(text).unwrap();
    assert_eq!(parsed[0]["keyword"], "giá");

    let listed = call_mcp(
        &session,
        json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "zalo_configure_autoreply",
                "arguments": { "action": "list" }
            }
        }),
        &temp_db(&dir),
    )
    .await;
    assert_eq!(listed["result"]["isError"], false);
    let payload: Value =
        serde_json::from_str(listed["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload["rules"][0]["id"], "rule_1");

    drop(cwd);
}

#[tokio::test]
async fn mcp_unknown_method_and_unknown_tool_report_errors() {
    let dir = tempfile::tempdir().unwrap();
    let session = test_session();

    let unknown_method = call_mcp(
        &session,
        json!({ "jsonrpc": "2.0", "id": 11, "method": "does/not/exist" }),
        &temp_db(&dir),
    )
    .await;
    assert_eq!(unknown_method["error"]["code"], -32601);

    let unknown_tool = call_mcp(
        &session,
        json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "tools/call",
            "params": { "name": "zalo_khong_ton_tai", "arguments": {} }
        }),
        &temp_db(&dir),
    )
    .await;
    assert_eq!(unknown_tool["result"]["isError"], true);
    assert!(unknown_tool["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("Unknown tool"));
}

#[tokio::test]
async fn rest_search_finds_vietnamese_message_by_substring() {
    let dir = tempfile::tempdir().unwrap();
    let db = temp_db(&dir);
    seed_store(&db);
    let session = test_session();

    let (status, body) =
        handle_rest_request(&session, "GET", "/api/v1/search?q=báo cáo", "", &db).await;
    assert_eq!(status, 200);
    assert_eq!(body["query"], "báo cáo");
    let results = body["results"].as_array().unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["msg_id"], "m1");
    assert_eq!(results[0]["thread_id"], "u1");

    let (status, body) =
        handle_rest_request(&session, "GET", "/api/v1/search?q=khong%20khop", "", &db).await;
    assert_eq!(status, 200);
    assert!(body["results"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn rest_schedule_and_cancel_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let db = temp_db(&dir);
    seed_store(&db);
    let session = test_session();

    let (status, scheduled) = handle_rest_request(
        &session,
        "POST",
        "/api/v1/messages/schedule",
        &json!({ "to_id": "u1", "text": "Nhắc họp", "when": "+15m" }).to_string(),
        &db,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(scheduled["ok"], true);
    let id = scheduled["scheduled"]["id"].as_i64().unwrap();

    let (status, list) =
        handle_rest_request(&session, "GET", "/api/v1/scheduled", "", &db).await;
    assert_eq!(status, 200);
    assert_eq!(list["scheduled"].as_array().unwrap().len(), 1);

    let (status, cancelled) = handle_rest_request(
        &session,
        "DELETE",
        &format!("/api/v1/scheduled/{id}"),
        "",
        &db,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(cancelled["cancelled"], true);

    let (status, list) =
        handle_rest_request(&session, "GET", "/api/v1/scheduled", "", &db).await;
    assert_eq!(status, 200);
    assert!(list["scheduled"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn rest_mcp_bridge_wraps_notifications_and_parse_errors() {
    let dir = tempfile::tempdir().unwrap();
    let db = temp_db(&dir);
    let session = test_session();

    let (status, _body) = handle_rest_request(
        &session,
        "POST",
        "/api/v1/mcp",
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }).to_string(),
        &db,
    )
    .await;
    assert_eq!(status, 202);

    let (status, body) =
        handle_rest_request(&session, "POST", "/api/v1/mcp", "{not json", &db).await;
    assert_eq!(status, 400);
    assert_eq!(body["error"]["code"], -32700);

    let (status, body) = handle_rest_request(
        &session,
        "POST",
        "/api/v1/mcp",
        &json!({ "jsonrpc": "2.0", "id": 13, "method": "initialize" }).to_string(),
        &db,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(body["result"]["protocolVersion"], "2024-11-05");
}

#[tokio::test]
async fn rest_unknown_route_lists_available_endpoints() {
    let dir = tempfile::tempdir().unwrap();
    let session = test_session();
    let (status, body) =
        handle_rest_request(&session, "GET", "/api/v1/khong-ton-tai", "", &temp_db(&dir)).await;
    assert_eq!(status, 404);
    assert_eq!(body["ok"], false);
    let endpoints = body["available_endpoints"].as_array().unwrap();
    assert!(endpoints.iter().any(|e| e.as_str() == Some("POST /api/v1/mcp")));
    assert!(endpoints.iter().any(|e| e.as_str() == Some("GET /api/v1/status")));
}
