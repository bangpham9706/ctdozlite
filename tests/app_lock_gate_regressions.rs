//! App Lock gating regression tests: the live external flag drives MCP/REST
//! access, the standalone `None` fallback stays fail-closed, and a mid-session
//! lock flip takes effect without recreating the runtime.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde_json::json;
use tokio::sync::Mutex;

use zalo_rust::api_mcp::{execute_tool, handle_rest_request_with_runtime, McpConfig, McpRuntime};
use zalo_rust::app_lock::AppLockConfig;
use zalo_rust::session::Session;

/// Exact denial text shared by every App Lock rejection surface.
const DENIAL: &str = "app_locked: Ứng dụng đang bị khóa bằng mã PIN (App Lock). \
Vui lòng mở khóa trước khi truy cập MCP/REST.";

fn runtime_with(config: McpConfig) -> Arc<McpRuntime> {
    McpRuntime::new(
        Arc::new(Mutex::new(
            Session::new(false, false, false).expect("session"),
        )),
        String::new(),
        config,
    )
}

/// Write an `app_lock.json` fixture with the given `enabled` setting.
fn app_lock_file(dir: &tempfile::TempDir, enabled: bool) -> PathBuf {
    let path = dir.path().join(format!("app_lock_{enabled}.json"));
    let cfg = AppLockConfig {
        enabled,
        salt_b64: if enabled { "AAAA".into() } else { String::new() },
        hash_b64: if enabled {
            format!("{}=", "A".repeat(43))
        } else {
            String::new()
        },
        ..AppLockConfig::default()
    };
    cfg.save_to_path(&path).expect("save app_lock fixture");
    path
}

#[test]
fn is_app_locked_matrix_external_flag_wins_and_none_falls_back() {
    let dir = tempfile::tempdir().unwrap();
    let enabled_path = app_lock_file(&dir, true);
    let disabled_path = app_lock_file(&dir, false);

    let locked_flag = Arc::new(AtomicBool::new(true));
    let unlocked_flag = Arc::new(AtomicBool::new(false));

    let cases: Vec<(McpConfig, bool, &str)> = vec![
        (
            McpConfig {
                external_app_locked: Some(locked_flag),
                app_lock_path: Some(disabled_path.clone()),
                ..McpConfig::default()
            },
            true,
            "Some(true) locks even when the persisted config is disabled",
        ),
        (
            McpConfig {
                external_app_locked: Some(unlocked_flag),
                app_lock_path: Some(enabled_path.clone()),
                ..McpConfig::default()
            },
            false,
            "Some(false) unlocks even when the persisted config is enabled",
        ),
        (
            McpConfig {
                external_app_locked: None,
                app_lock_path: Some(enabled_path),
                ..McpConfig::default()
            },
            true,
            "None with an enabled persisted config stays locked (fail-closed)",
        ),
        (
            McpConfig {
                external_app_locked: None,
                app_lock_path: Some(disabled_path),
                ..McpConfig::default()
            },
            false,
            "None with a disabled persisted config is unlocked",
        ),
    ];

    for (cfg, expected, label) in cases {
        assert_eq!(cfg.is_app_locked(), expected, "{label}");
        if expected {
            assert_eq!(
                cfg.check_app_unlocked().unwrap_err(),
                DENIAL,
                "{label}: denial text must stay exact"
            );
        } else {
            assert!(cfg.check_app_unlocked().is_ok(), "{label}");
        }
    }
}

#[tokio::test]
async fn execute_tool_denies_read_write_and_call_tools_when_locked() {
    let runtime = runtime_with(McpConfig {
        external_app_locked: Some(Arc::new(AtomicBool::new(true))),
        ..McpConfig::default()
    });

    let read = execute_tool(
        &runtime,
        "zalo_get_messages",
        &json!({ "thread_id": "u1" }),
    )
    .await;
    assert!(read.is_error);
    assert_eq!(read.json_payload["error"], DENIAL);

    let write = execute_tool(
        &runtime,
        "zalo_send_message",
        &json!({ "to_id": "u1", "text": "hi" }),
    )
    .await;
    assert!(write.is_error);
    assert_eq!(write.json_payload["error"], DENIAL);

    let call = execute_tool(&runtime, "zalo_call_make", &json!({ "partner_id": "u1" })).await;
    assert!(call.is_error);
    assert_eq!(
        call.json_payload["error"], DENIAL,
        "call tools must be gated before the call-bridge dispatch"
    );
}

#[tokio::test]
async fn execute_tool_reaches_handler_when_unlocked() {
    let runtime = runtime_with(McpConfig {
        external_app_locked: Some(Arc::new(AtomicBool::new(false))),
        ..McpConfig::default()
    });

    let status = execute_tool(&runtime, "zalo_status", &json!({})).await;
    assert!(!status.is_error, "status tool should run when unlocked");

    let send = execute_tool(&runtime, "zalo_send_message", &json!({})).await;
    assert_eq!(
        send.json_payload["error"], "Missing required argument: to_id",
        "unlocked write tool must reach its handler validation"
    );
}

#[tokio::test]
async fn rest_entry_denies_tool_and_direct_routes_when_locked() {
    let runtime = runtime_with(McpConfig {
        external_app_locked: Some(Arc::new(AtomicBool::new(true))),
        ..McpConfig::default()
    });

    for (method, target, body) in [
        ("GET", "/api/v1/threads", ""),
        ("GET", "/api/v1/scheduled", ""),
        ("GET", "/api/v1/export", ""),
        ("GET", "/api/v1/autoreply", ""),
        ("POST", "/api/v1/messages/send", "{\"to_id\":\"u1\",\"text\":\"hi\"}"),
    ] {
        let (status, payload) =
            handle_rest_request_with_runtime(&runtime, method, target, body).await;
        assert_eq!(status, 423, "{method} {target} must be denied when locked");
        assert_eq!(payload["error"], DENIAL, "{method} {target}");
    }

    let legacy_body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": "zalo_status", "arguments": {} }
    })
    .to_string();
    let (status, payload) =
        handle_rest_request_with_runtime(&runtime, "POST", "/api/v1/mcp", &legacy_body).await;
    assert_eq!(status, 200);
    assert_eq!(payload["error"]["code"], -32001);
    assert_eq!(payload["error"]["message"], DENIAL);

    let unlocked = runtime_with(McpConfig {
        external_app_locked: Some(Arc::new(AtomicBool::new(false))),
        ..McpConfig::default()
    });
    let (status, _) =
        handle_rest_request_with_runtime(&unlocked, "GET", "/api/v1/status", "").await;
    assert_eq!(status, 200, "unlocked REST status route should serve");
    let (status, _) =
        handle_rest_request_with_runtime(&unlocked, "GET", "/api/v1/nope", "").await;
    assert_eq!(status, 404, "unlocked unknown route keeps its 404");
}

#[tokio::test]
async fn live_flag_flip_gates_without_recreating_runtime() {
    let flag = Arc::new(AtomicBool::new(false));
    let runtime = runtime_with(McpConfig {
        external_app_locked: Some(flag.clone()),
        ..McpConfig::default()
    });

    let before = execute_tool(&runtime, "zalo_status", &json!({})).await;
    assert!(!before.is_error);

    flag.store(true, Ordering::Release);
    let locked = execute_tool(&runtime, "zalo_status", &json!({})).await;
    assert!(locked.is_error);
    assert_eq!(locked.json_payload["error"], DENIAL);
    let (status, payload) =
        handle_rest_request_with_runtime(&runtime, "GET", "/api/v1/status", "").await;
    assert_eq!(status, 423);
    assert_eq!(payload["error"], DENIAL);

    flag.store(false, Ordering::Release);
    let after = execute_tool(&runtime, "zalo_status", &json!({})).await;
    assert!(!after.is_error, "unlock must reopen the gate on the same runtime");
    let (status, _) =
        handle_rest_request_with_runtime(&runtime, "GET", "/api/v1/status", "").await;
    assert_eq!(status, 200);
}
