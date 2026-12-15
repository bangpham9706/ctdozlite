//! End-to-end MCP/REST integration tests adapted from the upstream MCP server
//! work: stdio binary behaviour, bound-thread scoping, privacy persistence and
//! HTTP bearer authentication. All tests are offline and use temp databases.

use std::io::{Read, Write};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex;

use zalo_rust::api_mcp::{handle_mcp_request_bound, run_local_http_server};
use zalo_rust::session::Session;
use zalo_rust::store::{MessageStore, StoredMessage, StoredThread};
use zalo_rust::thread_script;

/// Restores an environment variable when dropped, including on test panic.
struct EnvVarGuard {
    key: &'static str,
    previous: Option<String>,
}

impl EnvVarGuard {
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

fn wait_child_with_timeout(child: &mut Child, timeout: Duration) -> Output {
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let out_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let err_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf);
        buf
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait().expect("poll child status") {
            Some(status) => break status,
            None => {
                if Instant::now() >= deadline {
                    // Only ever the child this test spawned.
                    let _ = child.kill();
                    let _ = child.wait();
                    let out = out_handle.join().unwrap_or_default();
                    let err = err_handle.join().unwrap_or_default();
                    panic!(
                        "child process timed out after {timeout:?}; stdout={:?}; stderr={:?}",
                        String::from_utf8_lossy(&out),
                        String::from_utf8_lossy(&err)
                    );
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    };

    Output {
        status,
        stdout: out_handle.join().unwrap_or_default(),
        stderr: err_handle.join().unwrap_or_default(),
    }
}

/// Run `ctdozlite --mcp` with the given extra flags, feed the request lines on
/// stdin, then close stdin so the stdio server drains and exits.
fn run_stdio_session(extra_args: &[&str], envs: &[(&str, &str)], requests: &[&str]) -> Output {
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();

    let mut command = Command::new(env!("CARGO_BIN_EXE_ctdozlite"));
    command
        .args([
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--mcp",
            "--dev",
            "--mcp-no-bg-sync",
        ])
        .args(extra_args)
        .current_dir(dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in envs {
        command.env(key, value);
    }
    let mut child = command.spawn().expect("spawn ctdozlite --mcp");

    {
        let mut stdin = child.stdin.take().expect("piped stdin");
        for line in requests {
            writeln!(stdin, "{line}").expect("write json-rpc line");
        }
        stdin.flush().expect("flush stdin");
    }

    wait_child_with_timeout(&mut child, Duration::from_secs(20))
}

fn parse_stdout_responses(output: &Output) -> Vec<Value> {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut responses = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parsed: Value = serde_json::from_str(trimmed)
            .unwrap_or_else(|e| panic!("stdout line is not JSON-RPC ({e}): {trimmed:?}"));
        assert_eq!(parsed["jsonrpc"], "2.0");
        responses.push(parsed);
    }
    responses
}

fn response_with_id(responses: &[Value], id: i64) -> &Value {
    responses
        .iter()
        .find(|response| response["id"] == id)
        .unwrap_or_else(|| panic!("missing JSON-RPC response with id {id}"))
}

async fn read_http_response<S: tokio::io::AsyncRead + Unpin>(stream: &mut S) -> (u16, String) {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut raw = Vec::new();
        let mut tmp = [0u8; 2048];
        let header_end = loop {
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            let n = stream.read(&mut tmp).await.unwrap();
            assert!(n > 0, "EOF before HTTP headers");
            raw.extend_from_slice(&tmp[..n]);
        };
        let head = String::from_utf8_lossy(&raw[..header_end]).to_string();
        let status: u16 = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        let content_length: usize = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                if name.trim().eq_ignore_ascii_case("content-length") {
                    value.trim().parse().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);
        let body_start = header_end + 4;
        while raw.len() < body_start + content_length {
            let n = stream.read(&mut tmp).await.unwrap();
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&tmp[..n]);
        }
        let body_end = (body_start + content_length).min(raw.len());
        (
            status,
            String::from_utf8_lossy(&raw[body_start..body_end]).to_string(),
        )
    })
    .await
    .expect("stalled HTTP response")
}

#[test]
fn stdio_binary_emits_only_valid_jsonrpc_when_started_in_dev_mode() {
    let output = run_stdio_session(
        &[],
        &[],
        &[
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"zalo_status","arguments":{}}}"#,
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "ctdozlite --mcp exited non-zero ({:?}): stderr={stderr}",
        output.status.code()
    );

    let responses = parse_stdout_responses(&output);
    assert_eq!(
        responses.len(),
        3,
        "expected 3 JSON-RPC responses (notification yields none), stdout={:?}",
        String::from_utf8_lossy(&output.stdout)
    );

    let init = response_with_id(&responses, 1);
    assert_eq!(init["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(init["result"]["serverInfo"]["name"], "ctdozlite-mcp");

    let list = response_with_id(&responses, 2);
    let tools = list["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|tool| tool["name"] == "zalo_privacy"));

    let status_call = response_with_id(&responses, 3);
    assert_eq!(status_call["result"]["isError"], false);
    assert_eq!(status_call["result"]["content"][0]["type"], "text");
    let payload: Value = serde_json::from_str(
        status_call["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(payload["app"], "ctdozlite");
}

fn assert_read_only_denials(output: &Output) {
    assert!(
        output.status.success(),
        "stdio session must exit successfully"
    );
    let responses = parse_stdout_responses(output);
    assert_eq!(response_with_id(&responses, 1)["result"]["isError"], false);
    assert_eq!(
        response_with_id(&responses, 2)["result"]["isError"],
        true,
        "zalo_schedule_message must be denied in read-only mode"
    );
    assert_eq!(
        response_with_id(&responses, 3)["result"]["isError"],
        true,
        "zalo_configure_autoreply must be denied in read-only mode"
    );
}

#[test]
fn stdio_read_only_denies_mutating_tools_but_allows_status() {
    let requests = [
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"zalo_status","arguments":{}}}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"zalo_schedule_message","arguments":{"to_id":"u1","text":"Nhắc họp","when":"+15m"}}}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"zalo_configure_autoreply","arguments":{"action":"add","keyword":"giá","reply_text":"Bạn chờ chút nhé"}}}"#,
    ];

    // Without read-only the mutating calls reach the tools (the schedule write
    // succeeds against the account DB), so the denial below cannot be vacuous.
    let normal = run_stdio_session(&[], &[], &requests);
    assert!(normal.status.success());
    let normal = parse_stdout_responses(&normal);
    assert_eq!(response_with_id(&normal, 1)["result"]["isError"], false);
    assert_eq!(response_with_id(&normal, 2)["result"]["isError"], false);
    assert_eq!(response_with_id(&normal, 3)["result"]["isError"], false);

    let flag_only = run_stdio_session(
        &["--mcp-read-only"],
        &[("CTDOZLITE_MCP_READ_ONLY", "")],
        &requests,
    );
    assert_read_only_denials(&flag_only);

    let env_only = run_stdio_session(&[], &[("CTDOZLITE_MCP_READ_ONLY", "1")], &requests);
    assert_read_only_denials(&env_only);
}

#[tokio::test]
async fn privacy_setting_persists_when_enabled_via_bound_mcp_request() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("bound.db").display().to_string();
    {
        let mut store = MessageStore::open(&db_path).unwrap();
        store
            .upsert_thread(&StoredThread {
                thread_id: "t_bound".into(),
                name: "Bound".into(),
                is_group: false,
                last_ts: 1000,
                ..Default::default()
            })
            .unwrap();
    }

    let session = Arc::new(Mutex::new(Session::new(false, false, false).unwrap()));
    let bound = Some("t_bound".to_string());

    let privacy_off = handle_mcp_request_bound(
        &session,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "zalo_privacy",
                "arguments": { "action": "status", "thread_id": "t_bound" }
            }
        }),
        &db_path,
        &bound,
    )
    .await
    .unwrap();
    assert_eq!(privacy_off["result"]["isError"], false);
    let payload: Value =
        serde_json::from_str(privacy_off["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload["llm_read_attachments"], false);

    let privacy_on = handle_mcp_request_bound(
        &session,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "zalo_privacy",
                "arguments": { "action": "on", "thread_id": "t_bound" }
            }
        }),
        &db_path,
        &bound,
    )
    .await
    .unwrap();
    assert_eq!(privacy_on["result"]["isError"], false);

    let readback = handle_mcp_request_bound(
        &session,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "zalo_privacy",
                "arguments": { "action": "status", "thread_id": "t_bound" }
            }
        }),
        &db_path,
        &bound,
    )
    .await
    .unwrap();
    let payload: Value =
        serde_json::from_str(readback["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload["llm_read_attachments"], true);

    let store = MessageStore::open(&db_path).unwrap();
    assert!(thread_script::privacy_allowed(&store, "t_bound"));
}

#[tokio::test]
async fn bound_mode_allows_the_bound_thread_messages() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("bound.db").display().to_string();
    {
        let mut store = MessageStore::open(&db_path).unwrap();
        store
            .upsert_thread(&StoredThread {
                thread_id: "t_bound".into(),
                name: "Bound".into(),
                is_group: false,
                last_ts: 1000,
                ..Default::default()
            })
            .unwrap();
        store
            .upsert_message(&StoredMessage {
                msg_id: "m1".into(),
                thread_id: "t_bound".into(),
                sender_id: "u1".into(),
                sender_name: "An".into(),
                text: "xin chào".into(),
                msg_type: "chat.text".into(),
                ts: 1000,
                is_outgoing: false,
                raw_json: "{}".into(),
            })
            .unwrap();
    }

    let session = Arc::new(Mutex::new(Session::new(false, false, false).unwrap()));
    let bound = Some("t_bound".to_string());
    let response = handle_mcp_request_bound(
        &session,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "zalo_get_messages",
                "arguments": { "thread_id": "t_bound" }
            }
        }),
        &db_path,
        &bound,
    )
    .await
    .unwrap();
    assert_eq!(response["result"]["isError"], false);
    let payload: Value =
        serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload["messages"].as_array().unwrap().len(), 1);
    assert_eq!(payload["messages"][0]["msg_id"], "m1");
}

#[tokio::test]
async fn bound_mode_blocks_foreign_thread_messages() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("bound.db").display().to_string();
    let session = Arc::new(Mutex::new(Session::new(false, false, false).unwrap()));
    let bound = Some("group_12345".to_string());

    let response = handle_mcp_request_bound(
        &session,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "zalo_get_messages",
                "arguments": { "thread_id": "t_other" }
            }
        }),
        &db_path,
        &bound,
    )
    .await
    .unwrap();
    assert_eq!(response["result"]["isError"], true);
    assert!(response["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("wrong_thread:"));
}

#[tokio::test]
async fn bound_mode_blocks_global_search() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("bound.db").display().to_string();
    let session = Arc::new(Mutex::new(Session::new(false, false, false).unwrap()));
    let bound = Some("group_12345".to_string());

    let response = handle_mcp_request_bound(
        &session,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "zalo_search_messages",
                "arguments": { "query": "test" }
            }
        }),
        &db_path,
        &bound,
    )
    .await
    .unwrap();
    assert_eq!(response["result"]["isError"], true);
    assert!(response["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("wrong_thread:"));
}

#[tokio::test]
async fn bound_mode_blocks_autoreply_tool() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("bound.db").display().to_string();
    let session = Arc::new(Mutex::new(Session::new(false, false, false).unwrap()));
    let bound = Some("group_12345".to_string());

    let response = handle_mcp_request_bound(
        &session,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "zalo_configure_autoreply",
                "arguments": { "action": "list" }
            }
        }),
        &db_path,
        &bound,
    )
    .await
    .unwrap();
    assert_eq!(response["result"]["isError"], true);
    assert!(response["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("wrong_thread:"));
}

#[tokio::test]
async fn http_server_requires_bearer_token_before_dispatch() {
    let token = "test-token-not-a-secret";
    let _env_guard = EnvVarGuard::set("CTDOZLITE_API_TOKEN", token);

    let reserved = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = reserved.local_addr().unwrap().port();
    drop(reserved);

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("history.db").display().to_string();
    let session = Arc::new(Mutex::new(Session::new(false, false, false).unwrap()));
    let server = tokio::spawn(run_local_http_server(session, port, db_path));

    let addr = format!("127.0.0.1:{port}");
    let mut stream = None;
    for _ in 0..100 {
        match tokio::net::TcpStream::connect(&addr).await {
            Ok(connected) => {
                stream = Some(connected);
                break;
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    }
    let mut stream = stream.expect("HTTP server must start listening");

    stream
        .write_all(b"GET /api/v1/status HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
        .await
        .unwrap();
    let (status, _body) = read_http_response(&mut stream).await;
    assert_eq!(status, 401, "missing bearer token must be rejected");

    let mut stream = tokio::net::TcpStream::connect(&addr).await.unwrap();
    stream
        .write_all(
            b"GET /api/v1/status HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer wrong-token\r\n\r\n",
        )
        .await
        .unwrap();
    let (status, _body) = read_http_response(&mut stream).await;
    assert_eq!(status, 401, "wrong bearer token must be rejected");

    let mut stream = tokio::net::TcpStream::connect(&addr).await.unwrap();
    let request =
        format!("GET /api/v1/status HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let (status, body) = read_http_response(&mut stream).await;
    assert_eq!(status, 200);
    let payload: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(payload["logged_in"], false);

    let mut stream = tokio::net::TcpStream::connect(&addr).await.unwrap();
    stream
        .write_all(b"OPTIONS /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
        .await
        .unwrap();
    let (status, _body) = read_http_response(&mut stream).await;
    assert_eq!(
        status, 401,
        "OPTIONS preflight without bearer must be rejected"
    );

    let mut stream = tokio::net::TcpStream::connect(&addr).await.unwrap();
    let request = format!(
        "OPTIONS /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let (status, _body) = read_http_response(&mut stream).await;
    assert_eq!(status, 204, "OPTIONS preflight with bearer must succeed");

    server.abort();
}
