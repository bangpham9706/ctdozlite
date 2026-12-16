//! MCP session-mutation routing regressions: an MCP server embedded in the
//! daemon that owns the live session must queue account switches on the worker
//! (never replace the shared session itself) and refuse the two-step QR login
//! tools the daemon's own QR task owns.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use serde_json::json;
use tokio::sync::Mutex;

use zalo_rust::api_mcp::{execute_tool, McpConfig, McpRuntime};
use zalo_rust::gui::WorkerCmd;
use zalo_rust::session::Session;

fn unlocked_config() -> McpConfig {
    McpConfig {
        external_app_locked: Some(Arc::new(AtomicBool::new(false))),
        ..McpConfig::default()
    }
}

fn runtime() -> Arc<McpRuntime> {
    McpRuntime::new(
        Arc::new(Mutex::new(
            Session::new(false, false, false).expect("session"),
        )),
        String::new(),
        unlocked_config(),
    )
}

#[test]
fn daemon_route_exists_only_with_an_injected_worker_sender() {
    let runtime = runtime();
    assert!(runtime.daemon_worker_tx().is_none());
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    runtime.set_daemon_worker_tx(tx);
    assert!(runtime.daemon_worker_tx().is_some());
}

#[tokio::test]
async fn daemon_account_switch_queues_on_worker_without_replacing_the_session() {
    let runtime = runtime();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    runtime.set_daemon_worker_tx(tx);
    let gen_before = runtime.current_session_gen();
    let result = execute_tool(
        &runtime,
        "zalo_accounts",
        &json!({ "action": "switch", "target_uin": "123456789" }),
    )
    .await;
    assert!(!result.is_error, "{}", result.json_payload);
    assert_eq!(result.json_payload["queued"], true);
    assert_eq!(result.json_payload["switching_to"], "123456789");
    assert_eq!(
        runtime.current_session_gen(),
        gen_before,
        "the daemon path must not replace the shared session"
    );
    match rx.try_recv() {
        Ok(WorkerCmd::SwitchAccount { target_uin }) => assert_eq!(target_uin, "123456789"),
        _ => panic!("expected SwitchAccount queued on the daemon worker"),
    }
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn daemon_qr_login_tools_refuse_without_queueing_or_replacing_the_session() {
    let runtime = runtime();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    runtime.set_daemon_worker_tx(tx);
    let gen_before = runtime.current_session_gen();
    for tool in ["zalo_login_qr_start", "zalo_login_qr_complete"] {
        let result = execute_tool(&runtime, tool, &json!({})).await;
        assert!(result.is_error, "{tool} must refuse inside the daemon");
        let error = result.json_payload["error"].as_str().unwrap_or_default();
        assert!(error.contains("cửa sổ ctdozlite"), "{tool}: {error}");
    }
    assert_eq!(runtime.current_session_gen(), gen_before);
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn standalone_qr_complete_keeps_its_pending_qr_error() {
    let runtime = runtime();
    let result = execute_tool(&runtime, "zalo_login_qr_complete", &json!({})).await;
    assert!(result.is_error);
    assert!(
        result.json_payload["error"]
            .as_str()
            .unwrap_or_default()
            .contains("Chưa có mã QR"),
        "{}",
        result.json_payload
    );
}
