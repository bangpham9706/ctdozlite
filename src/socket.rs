//! Control websocket (`zpw_ws`) — the real-time transport.
//!
//! [O] Decoded from Zalo PC 26.10.11 (`pc-dist_compact-app-pc.*.js`):
//!
//! * URL — `Q[i] + "?" + commonParams`, then the client appends `&t=<ms>`
//!   (`getSocketUrl`, `_connectSocket`). `Q` is the login-config `zpw_ws` list.
//! * Frame — 4-byte header + UTF-8 JSON: `u8 version`, `u16 LE cmd`, `u8 subCmd`
//!   (`_send`, `_getHeader`, `_processEventBlob`).
//! * The server speaks first: `cmd 1` (`AUTHEN`) with `{key, encrypt, data}`.
//!   `key` is base64 and becomes the AES-GCM key (`_cipherKey`).
//! * `encrypt`: 0 plain, 1 base64+zlib, 2 AES-GCM+zlib, 3 AES-GCM
//!   (`_decrypt`, `_decompress`). AES-GCM blob = `iv(16) | aad(16) | ciphertext||tag`.
//! * After auth the payload lists the queues to pull (`data.ctrl_qCmds`); each is pulled with
//!   `{cmd, subCmd, data:{first, reqId:"req_N", lastId, preIds}}` (`doGetOffline`).
//! * Ping — `{version:1, cmd:2, subCmd:1, data:{eventId}}`; `_onPong` matches `eventId`.
//!
//! HTTP long-polling only ever carries durable actions; live VoIP invites are socket-only,
//! which is why a polling-only callee sees `act:"answer" status:5` and never `act:"request"`.

use aes::{Aes128, Aes256};
use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::AesGcm;
use anyhow::{anyhow, bail, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use futures_util::{SinkExt, StreamExt};
use generic_array::typenum::U16;
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::{COOKIE, ORIGIN, USER_AGENT};
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::frame::CloseFrame;
use tokio_tungstenite::tungstenite::Message;

use crate::session::{Session, COMMON_PARAMS};

// -- command codes (`A={AUTHEN:1,PING:2,...,CTRL_*}` in the bundle) -------------

pub const CMD_AUTHEN: u16 = 1;
pub const CMD_PING: u16 = 2;
pub const CMD_PING_ACTIVE: u16 = 4;
pub const SUB_KEEP_CONNECTION: u8 = 1;
pub const SUB_KEEP_ACTIVE: u8 = 2;

pub const CMD_CTRL_PUSH_CTRL: u16 = 601;
pub const CMD_CTRL_ACTION: u16 = 602;
pub const CMD_CTRL_PULL_CTRL: u16 = 603;
pub const CMD_CTRL_PULL_VOIP: u16 = 604;

pub const CMD_PUSH_MSG_1_1: u16 = 501;
pub const CMD_PUSH_MSG_GROUP: u16 = 521;
pub const CMD_PULL_MSG_1_1: u16 = 510;
pub const CMD_PULL_MSG_GROUP: u16 = 511;
pub const CMD_PULL_MSG_513: u16 = 513;
pub const CMD_PULL_MSG_514: u16 = 514;
pub const CMD_PULL_MSG_515: u16 = 515;
pub const CMD_PULL_MSG_517: u16 = 517;
pub const CMD_PULL_MSG_518: u16 = 518;
pub const CMD_HAS_MSG: u16 = 533;
pub const CMD_PUSH_MISS_MSG: u16 = 534;
pub const CMD_GET_MSG: u16 = 570;
pub const CMD_SYNC_REQUEST: u16 = 590;
pub const CMD_SYNC_ACK_DELETE: u16 = 591;
pub const CMD_SYNC_MOBILE_WAKE_UP: u16 = 592;

pub const WS_SYNC_REQUEST_TIMEOUT_MS: u64 = 10_000;
pub const WS_SYNC_ACK_DELETE_TIMEOUT_MS: u64 = 3_000;
pub const WS_SYNC_WAKEUP_TIMEOUT_MS: u64 = 3_000;

/// Typed acknowledgement returned by WS sync commands (`590` / `591` / `592`).
#[derive(Debug, Clone, PartialEq)]
pub struct WsSyncAck {
    pub cmd: u16,
    pub req_id: String,
    pub error_code: i64,
    pub error_message: String,
    pub data: Value,
}

impl WsSyncAck {
    /// True when the server acknowledged the command with `error_code == 0`.
    pub fn is_ok(&self) -> bool {
        self.error_code == 0
    }

    /// True when the server error code explicitly requests instant V1 fallback (`211` or `1034`).
    pub fn is_v1_fallback_error(&self) -> bool {
        self.error_code == 211 || self.error_code == 1034
    }
}

/// Error returned while waiting for a WS sync (`590` / `591` / `592`) server ACK.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsSyncAckError {
    /// No active WebSocket sender is currently connected.
    NotConnected,
    /// The active WebSocket closed or was reset before the ACK arrived.
    SocketClosed,
    /// No ACK arrived within the command's bounded timeout.
    Timeout { cmd: u16, timeout_ms: u64 },
    /// The server rejected the command with a non-zero `error_code` (e.g. `211`, `1034`).
    ServerError {
        cmd: u16,
        error_code: i64,
        error_message: String,
    },
}

impl WsSyncAckError {
    /// True when the server error code explicitly requests instant V1 fallback (`211` or `1034`).
    pub fn is_v1_fallback_error(&self) -> bool {
        matches!(
            self,
            Self::ServerError {
                error_code: 211 | 1034,
                ..
            }
        )
    }
}

impl std::fmt::Display for WsSyncAckError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotConnected => write!(f, "WebSocket not connected"),
            Self::SocketClosed => write!(f, "WebSocket closed while awaiting sync ACK"),
            Self::Timeout { cmd, timeout_ms } => {
                write!(f, "WS cmd {cmd} ACK timed out after {timeout_ms}ms")
            }
            Self::ServerError {
                cmd,
                error_code,
                error_message,
            } => {
                if error_message.is_empty() {
                    write!(f, "WS cmd {cmd} rejected with error_code={error_code}")
                } else {
                    write!(
                        f,
                        "WS cmd {cmd} rejected with error_code={error_code}: {error_message}"
                    )
                }
            }
        }
    }
}

impl std::error::Error for WsSyncAckError {}

type SyncAckSender = oneshot::Sender<std::result::Result<WsSyncAck, WsSyncAckError>>;
type SyncAckWaiterMap = std::collections::HashMap<String, (u64, SyncAckSender)>;

const INITIAL_RECONNECT_BACKOFF_SECS: u64 = 1;
const MAX_RECONNECT_BACKOFF_SECS: u64 = 30;
const HEALTHY_CONN_RESET_SECS: u64 = 10;

struct ActiveOutbound {
    conn_id: u64,
    authed: bool,
    tx: mpsc::UnboundedSender<Vec<u8>>,
}

static WS_OUTBOUND_TX: std::sync::Mutex<Option<ActiveOutbound>> = std::sync::Mutex::new(None);
static WS_ACTIVE_AUTHED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static WS_ACTIVE_CONN_ID: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static WS_CONN_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
static SYNC_REQ_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
static SYNC_ACK_WAITERS: std::sync::OnceLock<std::sync::Mutex<SyncAckWaiterMap>> =
    std::sync::OnceLock::new();
static WS_CONNECTED_NOTIFY: std::sync::OnceLock<tokio::sync::Notify> = std::sync::OnceLock::new();

fn ws_connected_notify() -> &'static tokio::sync::Notify {
    WS_CONNECTED_NOTIFY.get_or_init(tokio::sync::Notify::new)
}

fn sync_ack_waiters() -> &'static std::sync::Mutex<SyncAckWaiterMap> {
    SYNC_ACK_WAITERS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// Generate a collision-free WS sync `reqId` combining epoch milliseconds and an atomic sequence.
pub fn next_sync_req_id(cmd: u16) -> String {
    let seq = SYNC_REQ_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("req_{cmd}_{}_{seq}", now_ms())
}

/// Register a `reqId`-keyed `oneshot` waiter for an outbound WS sync command.
pub fn register_sync_ack_waiter(
    req_id: &str,
) -> oneshot::Receiver<std::result::Result<WsSyncAck, WsSyncAckError>> {
    let conn_id = WS_ACTIVE_CONN_ID.load(std::sync::atomic::Ordering::Acquire);
    let (tx, rx) = oneshot::channel();
    if let Ok(mut map) = sync_ack_waiters().lock() {
        map.insert(req_id.to_string(), (conn_id, tx));
    }
    rx
}

/// Drain and fail all pending WS sync ACK waiters immediately with [`WsSyncAckError::SocketClosed`].
pub fn clear_pending_sync_ack_waiters() -> usize {
    let drained: Vec<SyncAckSender> = match sync_ack_waiters().lock() {
        Ok(mut map) => map.drain().map(|(_, (_, tx))| tx).collect(),
        Err(_) => Vec::new(),
    };
    let count = drained.len();
    for tx in drained {
        let _ = tx.send(Err(WsSyncAckError::SocketClosed));
    }
    count
}

fn clear_pending_sync_ack_waiters_for_conn(conn_id: u64) -> usize {
    let drained: Vec<SyncAckSender> = match sync_ack_waiters().lock() {
        Ok(mut map) => {
            let keys: Vec<String> = map
                .iter()
                .filter_map(|(k, (cid, _))| (*cid == conn_id).then_some(k.clone()))
                .collect();
            keys.into_iter()
                .filter_map(|k| map.remove(&k).map(|(_, tx)| tx))
                .collect()
        }
        Err(_) => Vec::new(),
    };
    let count = drained.len();
    for tx in drained {
        let _ = tx.send(Err(WsSyncAckError::SocketClosed));
    }
    count
}

fn json_str_or_num(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn json_i64(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_str()?.trim().parse().ok())
}

/// Parse an inbound WS `590` / `591` / `592` ACK payload and resolve any matching `reqId` waiter.
pub fn complete_sync_ack_from_payload(cmd: u16, payload: &Value) -> bool {
    let parsed_inner = payload
        .get("data")
        .and_then(Value::as_str)
        .and_then(|s| serde_json::from_str::<Value>(s).ok());
    let data_node = parsed_inner
        .as_ref()
        .or_else(|| payload.get("data"))
        .unwrap_or(payload);

    let req_id = payload
        .get("reqId")
        .and_then(json_str_or_num)
        .or_else(|| data_node.get("reqId").and_then(json_str_or_num))
        .or_else(|| data_node.pointer("/data/reqId").and_then(json_str_or_num));
    let Some(req_id) = req_id else {
        return false;
    };

    let nested_error_code = [
        data_node.pointer("/data/error_code"),
        data_node.pointer("/data/errorCode"),
        data_node.pointer("/data/err"),
        data_node.get("error_code"),
        data_node.get("errorCode"),
        data_node.get("err"),
    ]
    .into_iter()
    .flatten()
    .filter_map(json_i64)
    .find(|&c| c != 0);

    let top_error_code = payload
        .get("error_code")
        .or_else(|| payload.get("errorCode"))
        .and_then(json_i64)
        .filter(|&c| c != 0);

    let error_code = top_error_code.or(nested_error_code).unwrap_or(0);

    let error_message = payload
        .get("error_message")
        .or_else(|| payload.get("errorMessage"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            data_node
                .pointer("/data/error_message")
                .or_else(|| data_node.pointer("/data/errorMessage"))
                .or_else(|| data_node.get("error_message"))
                .or_else(|| data_node.get("errorMessage"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_default()
        .to_string();

    let waiter = match sync_ack_waiters().lock() {
        Ok(mut map) => map.remove(&req_id).map(|(_, tx)| tx),
        Err(_) => None,
    };
    let Some(tx) = waiter else {
        return false;
    };

    if error_code != 0 {
        let _ = tx.send(Err(WsSyncAckError::ServerError {
            cmd,
            error_code,
            error_message,
        }));
    } else {
        let _ = tx.send(Ok(WsSyncAck {
            cmd,
            req_id,
            error_code,
            error_message,
            data: data_node.clone(),
        }));
    }
    true
}

/// True while the active account's `zpw_ws` WebSocket is connected and authenticated.
pub fn is_connected() -> bool {
    WS_ACTIVE_AUTHED.load(std::sync::atomic::Ordering::Acquire)
}

/// Compute `(sleep_delay_secs, next_backoff_secs)` after a WebSocket session ends.
///
/// Resets backoff to `INITIAL_RECONNECT_BACKOFF_SECS` whenever the session authenticated
/// and remained healthy for at least `HEALTHY_CONN_RESET_SECS`.
pub fn next_reconnect_backoff(
    current_backoff_secs: u64,
    authed_duration: Option<Duration>,
) -> (u64, u64) {
    if authed_duration.is_some_and(|d| d >= Duration::from_secs(HEALTHY_CONN_RESET_SECS)) {
        let delay = INITIAL_RECONNECT_BACKOFF_SECS;
        (delay, (delay * 2).min(MAX_RECONNECT_BACKOFF_SECS))
    } else {
        let delay =
            current_backoff_secs.clamp(INITIAL_RECONNECT_BACKOFF_SECS, MAX_RECONNECT_BACKOFF_SECS);
        (delay, (delay * 2).min(MAX_RECONNECT_BACKOFF_SECS))
    }
}

/// Wait up to `timeout` for the active `zpw_ws` connection to authenticate, returning
/// `false` early if `should_cancel()` becomes `true`.
pub async fn wait_until_connected<F>(timeout: Duration, mut should_cancel: F) -> bool
where
    F: FnMut() -> bool,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if should_cancel() {
            return false;
        }
        let notified = ws_connected_notify().notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if is_connected() {
            return true;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return false;
        }
        let step = (deadline - now).min(Duration::from_millis(250));
        let _ = tokio::time::timeout(step, notified).await;
    }
}

/// RAII handle owning one active outbound `zpw_ws` connection slot.
///
/// Dropping this handle clears global readiness if this connection is still active,
/// fails pending sync ACK waiters bound to its `conn_id`, and notifies active Sync V2
/// sessions bound to its `conn_id` via [`crate::sync_state::SyncSessionRegistry::fail_sessions_for_conn_on_socket_closed`].
pub struct ActiveWsConnectionHandle {
    conn_id: u64,
}

impl ActiveWsConnectionHandle {
    /// Returns this connection's monotonic identifier.
    #[must_use]
    pub fn conn_id(&self) -> u64 {
        self.conn_id
    }

    /// Marks this connection authenticated if it is still the active outbound socket,
    /// returning `false` if a newer connection has already replaced it.
    pub fn mark_authenticated(&self) -> bool {
        let marked = {
            let mut g = WS_OUTBOUND_TX.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(active) = g.as_mut().filter(|a| a.conn_id == self.conn_id) {
                active.authed = true;
                WS_ACTIVE_AUTHED.store(true, std::sync::atomic::Ordering::Release);
                true
            } else {
                false
            }
        };
        if marked {
            ws_connected_notify().notify_waiters();
        }
        marked
    }
}

impl Drop for ActiveWsConnectionHandle {
    fn drop(&mut self) {
        {
            let mut g = WS_OUTBOUND_TX.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(g.as_ref(), Some(active) if active.conn_id == self.conn_id) {
                WS_ACTIVE_AUTHED.store(false, std::sync::atomic::Ordering::Release);
                *g = None;
            }
        }
        clear_pending_sync_ack_waiters_for_conn(self.conn_id);
        crate::sync_state::SyncSessionRegistry::global()
            .fail_sessions_for_conn_on_socket_closed(self.conn_id);
    }
}

/// Register a newly connected (not yet authenticated) active `zpw_ws` outbound sender,
/// atomically clearing authenticated readiness until [`ActiveWsConnectionHandle::mark_authenticated`]
/// succeeds on this connection.
pub fn register_active_connection(
    out_tx: mpsc::UnboundedSender<Vec<u8>>,
) -> ActiveWsConnectionHandle {
    let conn_id = WS_CONN_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    {
        let mut g = WS_OUTBOUND_TX.lock().unwrap_or_else(|e| e.into_inner());
        WS_ACTIVE_CONN_ID.store(conn_id, std::sync::atomic::Ordering::Release);
        WS_ACTIVE_AUTHED.store(false, std::sync::atomic::Ordering::Release);
        *g = Some(ActiveOutbound {
            conn_id,
            authed: false,
            tx: out_tx,
        });
    }
    ActiveWsConnectionHandle { conn_id }
}

/// True when `conn_id` is still the active, authenticated `zpw_ws` connection.
pub fn is_conn_active(conn_id: u64) -> bool {
    let g = WS_OUTBOUND_TX.lock().unwrap_or_else(|e| e.into_inner());
    matches!(g.as_ref(), Some(active) if active.conn_id == conn_id && active.authed)
}

/// Send a raw encoded frame over the active `zpw_ws` WebSocket if connected.
pub fn send_ws_frame(cmd: u16, sub_cmd: u8, version: u8, data: Option<&Value>) -> bool {
    let frame = encode_frame(cmd, sub_cmd, version, data);
    let guard = WS_OUTBOUND_TX.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(ref active) = *guard {
        return active.tx.send(frame).is_ok();
    }
    false
}

fn send_ws_frame_authed(cmd: u16, sub_cmd: u8, version: u8, data: Option<&Value>) -> bool {
    let frame = encode_frame(cmd, sub_cmd, version, data);
    let guard = WS_OUTBOUND_TX.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(ref active) = *guard {
        if active.authed {
            return active.tx.send(frame).is_ok();
        }
    }
    false
}

fn send_ws_frame_with_waiter(
    cmd: u16,
    sub_cmd: u8,
    version: u8,
    data: Option<&Value>,
    req_id: &str,
    require_authed: bool,
) -> Option<(
    u64,
    oneshot::Receiver<std::result::Result<WsSyncAck, WsSyncAckError>>,
)> {
    let frame = encode_frame(cmd, sub_cmd, version, data);
    let guard = WS_OUTBOUND_TX.lock().unwrap_or_else(|e| e.into_inner());
    let active = guard.as_ref()?;
    if require_authed && !active.authed {
        return None;
    }
    let conn_id = active.conn_id;
    let (waiter_tx, rx) = oneshot::channel();
    if let Ok(mut map) = sync_ack_waiters().lock() {
        map.insert(req_id.to_string(), (conn_id, waiter_tx));
    }
    if active.tx.send(frame).is_ok() {
        Some((conn_id, rx))
    } else {
        if let Ok(mut map) = sync_ack_waiters().lock() {
            map.remove(req_id);
        }
        None
    }
}

/// Build the flat JSON body for WS `cmd 592` (`{ syncId, toDevice: 0, reqId }`).
pub fn build_mobile_wakeup_body(sync_id: &str, req_id: &str) -> Value {
    json!({
        "reqId": req_id,
        "syncId": sync_id,
        "toDevice": 0
    })
}

/// Build the nested `{ data, reqId }` JSON body for WS `cmd 590`.
pub fn build_sync_request_body(payload: &Value, req_id: &str) -> Value {
    json!({
        "reqId": req_id,
        "data": payload
    })
}

/// Build the nested `{ data: { syncId, toDevice: 0, reason }, reqId }` JSON body for WS `cmd 591`.
pub fn build_sync_ack_delete_body(sync_id: &str, reason: u8, req_id: &str) -> Value {
    json!({
        "reqId": req_id,
        "data": {
            "syncId": sync_id,
            "toDevice": 0,
            "reason": reason,
        }
    })
}

struct AckWaiterGuard(Option<String>);
impl Drop for AckWaiterGuard {
    fn drop(&mut self) {
        if let Some(req_id) = self.0.take() {
            if let Ok(mut map) = sync_ack_waiters().lock() {
                map.remove(&req_id);
            }
        }
    }
}

async fn send_sync_cmd_and_wait_with_conn(
    cmd: u16,
    req_id: String,
    body: &Value,
    timeout_ms: u64,
    require_authed: bool,
) -> std::result::Result<(u64, WsSyncAck), WsSyncAckError> {
    let Some((conn_id, rx)) =
        send_ws_frame_with_waiter(cmd, 0, 1, Some(body), &req_id, require_authed)
    else {
        return Err(WsSyncAckError::NotConnected);
    };
    let mut guard = AckWaiterGuard(Some(req_id));
    match tokio::time::timeout(Duration::from_millis(timeout_ms), rx).await {
        Ok(Ok(res)) => {
            guard.0 = None;
            res.map(|ack| (conn_id, ack))
        }
        Ok(Err(_)) => {
            guard.0 = None;
            Err(WsSyncAckError::SocketClosed)
        }
        Err(_) => Err(WsSyncAckError::Timeout { cmd, timeout_ms }),
    }
}

/// Emit `SYNC_MESSAGE.REQUEST_MOBILE_WAKE_UP` (`cmd 592`, `subCmd 0`) over the live WebSocket
/// to wake up the user's phone Zalo client for cross-device message sync.
pub fn send_mobile_wakeup(sync_id: &str) -> bool {
    let req_id = next_sync_req_id(CMD_SYNC_MOBILE_WAKE_UP);
    let body = build_mobile_wakeup_body(sync_id, &req_id);
    send_ws_frame(CMD_SYNC_MOBILE_WAKE_UP, 0, 1, Some(&body))
}

/// Emit `SYNC_MESSAGE.REQUEST_MOBILE_WAKE_UP` (`cmd 592`) and await its correlated WS ACK
/// within [`WS_SYNC_WAKEUP_TIMEOUT_MS`] (`3_000 ms`).
pub async fn send_mobile_wakeup_and_wait(
    sync_id: &str,
) -> std::result::Result<WsSyncAck, WsSyncAckError> {
    let req_id = next_sync_req_id(CMD_SYNC_MOBILE_WAKE_UP);
    let body = build_mobile_wakeup_body(sync_id, &req_id);
    send_sync_cmd_and_wait_with_conn(
        CMD_SYNC_MOBILE_WAKE_UP,
        req_id,
        &body,
        WS_SYNC_WAKEUP_TIMEOUT_MS,
        false,
    )
    .await
    .map(|(_, ack)| ack)
}

/// Emit `SYNC_MESSAGE.REQUEST` (`cmd 590`, `subCmd 0`) over the live authenticated WebSocket.
pub fn send_sync_message_ws_request(payload: &Value) -> bool {
    let req_id = next_sync_req_id(CMD_SYNC_REQUEST);
    let body = build_sync_request_body(payload, &req_id);
    send_ws_frame_authed(CMD_SYNC_REQUEST, 0, 1, Some(&body))
}

/// Emit `SYNC_MESSAGE.REQUEST` (`cmd 590`) over an authenticated active `zpw_ws`
/// connection and await its correlated WS ACK within [`WS_SYNC_REQUEST_TIMEOUT_MS`]
/// (`10_000 ms`), returning `(conn_id, ack)` on success.
pub async fn send_sync_message_ws_request_and_wait_with_conn(
    payload: &Value,
) -> std::result::Result<(u64, WsSyncAck), WsSyncAckError> {
    let req_id = next_sync_req_id(CMD_SYNC_REQUEST);
    let body = build_sync_request_body(payload, &req_id);
    send_sync_cmd_and_wait_with_conn(
        CMD_SYNC_REQUEST,
        req_id,
        &body,
        WS_SYNC_REQUEST_TIMEOUT_MS,
        true,
    )
    .await
}

/// Emit `SYNC_MESSAGE.REQUEST` (`cmd 590`) and await its correlated WS ACK within
/// [`WS_SYNC_REQUEST_TIMEOUT_MS`] (`10_000 ms`), surfacing server error codes (`211`, `1034`) immediately.
pub async fn send_sync_message_ws_request_and_wait(
    payload: &Value,
) -> std::result::Result<WsSyncAck, WsSyncAckError> {
    send_sync_message_ws_request_and_wait_with_conn(payload)
        .await
        .map(|(_, ack)| ack)
}

/// Mã lý do giải phóng phiên Sync V2 (`cmd 591`, `app.asar` `DisposeReason` enum).
pub const SYNC_DISPOSE_USER_CANCEL: u8 = 0;
pub const SYNC_DISPOSE_SUCCESS: u8 = 1;
pub const SYNC_DISPOSE_ERROR: u8 = 2;
pub const SYNC_DISPOSE_OUTDATED: u8 = 3;

/// Emit `SYNC_MESSAGE.ACK_DELETE_SYNC_SESSION` (`cmd 591`, `subCmd 0`).
/// Zalo PC gửi khi release session (xong/huỷ/lỗi) — server/phone dọn session.
/// Lưu ý: `reason` trên wire BẮT BUỘC là số nguyên `0..=3` (`UserCancel=0`, `SyncSuccess=1`,
/// `Error=2`, `OutDated=3`), gửi chuỗi sẽ bị server từ chối khiến Zalo Mobile treo "Đang đồng bộ tin nhắn...".
pub fn send_sync_ack_delete(sync_id: &str, reason: u8) -> bool {
    let req_id = next_sync_req_id(CMD_SYNC_ACK_DELETE);
    let body = build_sync_ack_delete_body(sync_id, reason, &req_id);
    let ok = send_ws_frame(CMD_SYNC_ACK_DELETE, 0, 1, Some(&body));
    crate::logger::log_sync(&format!(
        "591 gửi: sync={} reason={} ws_591={ok}",
        sync_id, reason
    ));
    ok
}

/// Emit `SYNC_MESSAGE.ACK_DELETE_SYNC_SESSION` (`cmd 591`) and await its correlated WS ACK
/// within [`WS_SYNC_ACK_DELETE_TIMEOUT_MS`] (`3_000 ms`).
pub async fn send_sync_ack_delete_and_wait(
    sync_id: &str,
    reason: u8,
) -> std::result::Result<WsSyncAck, WsSyncAckError> {
    let req_id = next_sync_req_id(CMD_SYNC_ACK_DELETE);
    let body = build_sync_ack_delete_body(sync_id, reason, &req_id);
    let res = send_sync_cmd_and_wait_with_conn(
        CMD_SYNC_ACK_DELETE,
        req_id,
        &body,
        WS_SYNC_ACK_DELETE_TIMEOUT_MS,
        false,
    )
    .await
    .map(|(_, ack)| ack);
    crate::logger::log_sync(&format!(
        "591 ack: sync={} reason={} ok={}",
        sync_id,
        reason,
        res.is_ok()
    ));
    res
}
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                  (KHTML, like Gecko) ZaloPC/26.10.11 Chrome/122.0.0.0 Electron/29.0.0 Safari/537.36";

const PING_SECS: u64 = 15;

/// Inbound silence window as a multiple of the ping interval: two missed pongs close it.
const SILENCE_PING_MULTIPLIER: u32 = 3;

/// Reconnect pacing: the first delay, the cap it doubles up to, and the uptime
/// that forgives the accumulated delay.
const BACKOFF_BASE_SECS: u64 = 2;
const BACKOFF_MAX_SECS: u64 = 30;
const BACKOFF_STABLE_SECS: u64 = 60;

/// Jitter around a reconnect delay: ±25%.
const BACKOFF_JITTER: f64 = 0.25;

/// Server error code meaning this shard does not host the session.
const NOT_FOUND_WORKER_CODE: u16 = 3002;

// -- wire level ----------------------------------------------------------------

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn trace_on() -> bool {
    // The environment does not change while running; one lookup is enough.
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("ZCALL_WS_TRACE").ok().as_deref() == Some("1"))
}

fn trace(msg: impl std::fmt::Display) {
    if trace_on() {
        eprintln!("[ws] {msg}");
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max).collect();
        out.push('…');
        out
    }
}

/// Encode one frame: `u8 version | u16 LE cmd | u8 subCmd | JSON body`.
pub fn encode_frame(cmd: u16, sub_cmd: u8, version: u8, data: Option<&Value>) -> Vec<u8> {
    let body = data.map(|d| d.to_string()).unwrap_or_default();
    let mut out = Vec::with_capacity(4 + body.len());
    out.push(version);
    out.extend_from_slice(&cmd.to_le_bytes());
    out.push(sub_cmd);
    out.extend_from_slice(body.as_bytes());
    out
}

/// Decode one frame into `(version, cmd, subCmd, JSON)`.
pub fn decode_frame(buf: &[u8]) -> Option<(u8, u16, u8, Value)> {
    if buf.len() < 4 {
        return None;
    }
    let version = buf[0];
    let cmd = u16::from_le_bytes([buf[1], buf[2]]);
    let sub_cmd = buf[3];
    let body = &buf[4..];
    if body.is_empty() {
        return Some((version, cmd, sub_cmd, Value::Null));
    }
    let value = serde_json::from_slice(body).ok()?;
    Some((version, cmd, sub_cmd, value))
}

/// `decodeURIComponent` for the AES branch, tolerating raw `+`/`/`/`=` base64.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Inflate a decrypted payload.
///
/// [O] The server sends **gzip** (`1f 8b 08 …`) for `encrypt` 2/3; the JS side calls a generic
/// `inflate` helper that sniffs the container. Older captures decoded zlib, so try gzip first
/// (by magic), then zlib, then raw deflate.
fn inflate(buf: &[u8]) -> Result<Vec<u8>> {
    use std::io::Read;
    if trace_on() {
        let head: String = buf.iter().take(12).map(|b| format!("{b:02x}")).collect();
        trace(format!("inflate input {} bytes head={head}", buf.len()));
    }
    let attempts: [(&str, fn(&[u8]) -> Box<dyn Read + '_>); 2] = [
        ("gzip", |b| Box::new(flate2::read::GzDecoder::new(b))),
        ("zlib", |b| Box::new(flate2::read::ZlibDecoder::new(b))),
    ];
    let order: [usize; 2] = if buf.starts_with(&[0x1f, 0x8b]) {
        [0, 1]
    } else {
        [1, 0]
    };
    let mut last_err: Option<anyhow::Error> = None;
    for idx in order {
        let (name, make) = attempts[idx];
        let mut out = Vec::new();
        match make(buf).read_to_end(&mut out) {
            Ok(_) if !out.is_empty() => {
                trace(format!("inflate ok via {name}: {} -> {} bytes", buf.len(), out.len()));
                return Ok(out);
            }
            Ok(_) => last_err = Some(anyhow!("{name}: empty output")),
            Err(e) => last_err = Some(anyhow!("{name}: {e}")),
        }
    }
    let mut out = Vec::new();
    flate2::read::DeflateDecoder::new(buf).read_to_end(&mut out)?;
    if out.is_empty() {
        return Err(last_err.unwrap_or_else(|| anyhow!("empty inflate output")));
    }
    Ok(out)
}

/// AES-GCM with a 16-byte nonce: `iv(16) | aad(16) | ciphertext||tag(16)`.
fn gcm_decrypt(key: &[u8], blob: &[u8]) -> Result<Vec<u8>> {
    if blob.len() < 48 {
        bail!("aes-gcm blob too short ({})", blob.len());
    }
    let nonce = aes_gcm::Nonce::<U16>::from_slice(&blob[..16]);
    let payload = Payload {
        msg: &blob[32..],
        aad: &blob[16..32],
    };
    let plain = match key.len() {
        32 => AesGcm::<Aes256, U16>::new_from_slice(key)
            .map_err(|e| anyhow!("aes key: {e}"))?
            .decrypt(nonce, payload)
            .map_err(|e| anyhow!("aes-gcm: {e}"))?,
        16 => AesGcm::<Aes128, U16>::new_from_slice(key)
            .map_err(|e| anyhow!("aes key: {e}"))?
            .decrypt(nonce, payload)
            .map_err(|e| anyhow!("aes-gcm: {e}"))?,
        n => bail!("unsupported AES key length {n}"),
    };
    Ok(plain)
}

/// Apply the envelope's `encrypt` scheme to its `data` field.
pub fn decrypt_payload(cipher_key: Option<&[u8]>, encrypt: u8, data: &str) -> Result<Vec<u8>> {
    match encrypt {
        0 => Ok(data.as_bytes().to_vec()),
        1 => inflate(&B64.decode(data)?),
        2 => {
            let key = cipher_key.ok_or_else(|| anyhow!("no cipher key"))?;
            let raw = B64.decode(percent_decode(data))?;
            inflate(&gcm_decrypt(key, &raw)?)
        }
        3 => {
            let key = cipher_key.ok_or_else(|| anyhow!("no cipher key"))?;
            let raw = B64.decode(percent_decode(data))?;
            gcm_decrypt(key, &raw)
        }
        other => bail!("unsupported encrypt type {other}"),
    }
}

// -- client --------------------------------------------------------------------

/// One decrypted socket event.
#[derive(Debug, Clone)]
pub struct WsEvent {
    pub cmd: u16,
    pub sub_cmd: u8,
    pub version: u8,
    /// Decrypted body when possible, otherwise the raw envelope.
    pub payload: Value,
}

impl WsEvent {
    /// `true` for anything that may carry a VoIP invite (`601` push, `604` pull page).
    pub fn is_voip_ish(&self) -> bool {
        matches!(
            self.cmd,
            CMD_CTRL_PUSH_CTRL | CMD_CTRL_ACTION | CMD_CTRL_PULL_CTRL | CMD_CTRL_PULL_VOIP
        )
    }

    /// `true` for real-time or offline chat message frames (`501`, `521`, `510`, `511`, `515`, `570`, …).
    pub fn is_chat_ish(&self) -> bool {
        matches!(
            self.cmd,
            CMD_PUSH_MSG_1_1
                | CMD_PUSH_MSG_GROUP
                | CMD_PULL_MSG_1_1
                | CMD_PULL_MSG_GROUP
                | CMD_PULL_MSG_513
                | CMD_PULL_MSG_514
                | CMD_PULL_MSG_515
                | CMD_PULL_MSG_517
                | CMD_PULL_MSG_518
                | CMD_PUSH_MISS_MSG
                | CMD_GET_MSG
        )
    }
}

fn build_url(sess: &Session, endpoint_idx: usize) -> String {
    let endpoints = &sess.domains.ws;
    let base = std::env::var("ZCALL_WS")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            if endpoints.is_empty() {
                None
            } else {
                Some(endpoints[endpoint_idx % endpoints.len()].clone())
            }
        })
        .unwrap_or_else(|| "wss://ws1-msg.chat.zalo.me".to_string());
    // The server's `zlpws` front end answers `501 Not Implemented` to a request line with an
    // empty path (`GET ?zpw_ver=...`), so always send an explicit `/`.
    let (host, query) = match base.split_once('?') {
        Some((h, q)) => (h, Some(q)),
        None => (base.as_str(), None),
    };
    // Authority-only URLs (`wss://host`) need an explicit `/` before the query string.
    let after_scheme = host.split_once("://").map(|(_, rest)| rest).unwrap_or(host);
    let has_path = after_scheme.contains('/');
    let mut url = format!("{host}{}", if has_path { "" } else { "/" });
    let extra = format!("{}&t={}", COMMON_PARAMS, now_ms());
    url.push('?');
    if let Some(q) = query {
        url.push_str(q);
        url.push('&');
    }
    url.push_str(&extra);
    url
}

/// Queues the server told us to pull.
///
/// The auth payload lists the exact shard-local queue names (`603_1`, `610_1`, …); pulling a
/// queue the worker does not own (e.g. `604_0`) closes the socket with `3002 NOT_FOUND_WORKER`,
/// so only server-listed queues are used unless `ZCALL_WS_FORCE_VOIP=1` asks for `604_0`.
fn queues_from_auth(auth: &Value) -> Vec<(u16, u8)> {
    let mut out: Vec<(u16, u8)> = Vec::new();
    for key in ["ctrl_qCmds", "qCmds"] {
        if let Some(arr) = auth.pointer(&format!("/data/{key}")).and_then(|v| v.as_array()) {
            for q in arr {
                let cmd = q.get("cmd").and_then(|v| v.as_u64());
                let sub = q.get("subCmd").and_then(|v| v.as_u64()).unwrap_or(0);
                if let Some(cmd) = cmd {
                    let pair = (cmd as u16, sub as u8);
                    if !out.contains(&pair) {
                        out.push(pair);
                    }
                }
            }
        }
    }
    if std::env::var("ZCALL_WS_FORCE_VOIP").ok().as_deref() == Some("1")
        && !out.iter().any(|(c, _)| *c == CMD_CTRL_PULL_VOIP)
    {
        out.push((CMD_CTRL_PULL_VOIP, 0));
    }
    out
}

/// Extract the latest queue cursor (`lastActionId`, `queueStatus.<q>.lastId`, or max `controls[].actionId`)
/// from a decrypted WebSocket pull/push payload so reconnects do not replay old events from `lastId: 1`.
pub fn extract_queue_cursor(cmd: u16, sub_cmd: u8, payload: &Value) -> Option<Value> {
    let qkey = format!("{cmd}_{sub_cmd}");
    if let Some(v) = payload
        .pointer("/data/lastActionId")
        .or_else(|| payload.pointer(&format!("/data/queueStatus/{qkey}/lastId")))
    {
        let valid = match v {
            Value::Number(n) => n.as_i64().unwrap_or(0) > 1,
            Value::String(s) => !s.is_empty() && s != "0" && s != "1",
            _ => false,
        };
        if valid {
            return Some(v.clone());
        }
    }
    let controls = payload.pointer("/data/controls").and_then(Value::as_array)?;
    let mut best: Option<(u64, String)> = None;
    for item in controls {
        let Some(raw) = item.get("actionId") else {
            continue;
        };
        let (num, text) = match raw {
            Value::String(s) => (s.parse::<u64>().ok()?, s.clone()),
            Value::Number(n) => {
                let u = n.as_u64()?;
                (u, u.to_string())
            }
            _ => continue,
        };
        if best.as_ref().is_none_or(|(b, _)| num > *b) {
            best = Some((num, text));
        }
    }
    best.map(|(_, s)| Value::String(s))
}

/// Build an initial or resumed WebSocket queue pull frame.
///
/// Uses `first: true, lastId: 1` when no cursor has been observed yet, and resumes from
/// `cursor` (`first: false`) on subsequent reconnects so stale control events are not replayed.
pub fn pull_frame_with_cursor(
    cmd: u16,
    sub_cmd: u8,
    req_id: &str,
    cursor: Option<&Value>,
) -> Vec<u8> {
    let data = match cursor {
        Some(last_id) => json!({
            "first": false,
            "reqId": req_id,
            "lastId": last_id,
            "preIds": [],
        }),
        None => json!({
            "first": true,
            "reqId": req_id,
            "lastId": 1,
            "preIds": [],
        }),
    };
    encode_frame(cmd, sub_cmd, 1, Some(&data))
}

fn pull_next_frame(
    cmd: u16,
    sub_cmd: u8,
    req_id: &str,
    last_id: Value,
    pre_ids: Value,
) -> Vec<u8> {
    let data = json!({
        "first": false,
        "reqId": req_id,
        "lastId": last_id,
        "preIds": pre_ids,
    });
    encode_frame(cmd, sub_cmd, 1, Some(&data))
}

/// Connect, authenticate, pull the control/voip queues, then stream events.
///
/// Reconnects forever with capped, jittered backoff. Dropping the returned receiver stops the task.
pub fn spawn(sess: Session) -> mpsc::UnboundedReceiver<WsEvent> {
    spawn_with_role(sess, SocketRole::Active, SocketOptions::default())
}

/// Like [`spawn`], for an account that is signed in but not shown in the UI.
///
/// The socket only receives: it never becomes the target of [`send_ws_frame`], so
/// outbound frames of the active account cannot leak onto another account's connection.
pub fn spawn_passive(sess: Session) -> mpsc::UnboundedReceiver<WsEvent> {
    spawn_with_role(sess, SocketRole::Passive, SocketOptions::default())
}

/// Supervisor tuning for tests; production callers use [`SocketOptions::default`].
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SocketOptions {
    /// Replaces the ping interval, and with it the 3x inbound silence watchdog.
    ///
    /// Production always derives both from the existing ping constant; integration
    /// tests inject a short value so the watchdog fires quickly without asserting
    /// any wall-clock timing.
    pub ping_interval: Option<Duration>,
}

/// Like [`spawn`], with test tuning.
#[doc(hidden)]
pub fn spawn_with_options(sess: Session, opts: SocketOptions) -> mpsc::UnboundedReceiver<WsEvent> {
    spawn_with_role(sess, SocketRole::Active, opts)
}

/// Whether a socket carries the UI's outbound frames or only listens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SocketRole {
    Active,
    Passive,
}

/// Watchdog state at one instant: the deadline to wait for and whether it passed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SilenceDeadline {
    /// Instant at which inbound silence exceeds the watchdog window.
    pub deadline: Instant,
    /// True when `now` is at or past `deadline`.
    pub expired: bool,
}

/// Decide the silence watchdog deadline for `last_inbound` at `now`.
///
/// Pure: the clock is injected and nothing here does I/O. The window is
/// [`SILENCE_PING_MULTIPLIER`] ping intervals, so it tracks the existing ping
/// source instead of a second interval constant. A window that cannot be
/// represented on the `Instant` timeline is treated as already expired.
pub fn silence_deadline(
    last_inbound: Instant,
    ping_interval: Duration,
    now: Instant,
) -> SilenceDeadline {
    let window = ping_interval.saturating_mul(SILENCE_PING_MULTIPLIER);
    let deadline = last_inbound.checked_add(window).unwrap_or(now);
    SilenceDeadline {
        deadline,
        expired: now >= deadline,
    }
}

/// Apply the ±25% reconnect jitter to `base`.
///
/// `factor` is the injected position inside the window (`0.0` = −25%, `0.5` =
/// unchanged, `1.0` = +25%). It is clamped, so the result is never negative and
/// never exceeds 1.25x the base. Tests inject the factor and the caller derives
/// it from the clock, so no randomness source is needed anywhere.
pub fn jittered_backoff(base: Duration, factor: f64) -> Duration {
    let factor = if factor.is_finite() {
        factor.clamp(0.0, 1.0)
    } else {
        0.5
    };
    let scale = 1.0 - BACKOFF_JITTER + 2.0 * BACKOFF_JITTER * factor;
    Duration::try_from_secs_f64(base.as_secs_f64() * scale).unwrap_or(Duration::MAX)
}

/// Clock-derived jitter position in `[0, 1)`; the pure helper does the math.
fn jitter_factor() -> f64 {
    (now_ms() % 1000) as f64 / 1000.0
}

/// Whether a reconnect starts the backoff over.
///
/// Only a session that authenticated and then heard from the server again, or a
/// connection that stayed up past [`BACKOFF_STABLE_SECS`], earns that; connect,
/// handshake and auth failures keep the accumulated delay.
fn should_reset_backoff(authed: bool, first_inbound_after_auth: bool, stable: Duration) -> bool {
    (authed && first_inbound_after_auth) || stable > Duration::from_secs(BACKOFF_STABLE_SECS)
}

/// Why a connection ended, which decides endpoint rotation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DisconnectKind {
    /// The HTTP upgrade failed: another shard may answer.
    Handshake,
    /// The server answered `3002 NOT_FOUND_WORKER`: this shard does not host the session.
    WorkerNotFound,
    /// Silence, EOF, close, IO error or auth rejection: retry the same endpoint.
    Other,
}

impl DisconnectKind {
    /// Whether the next attempt should move to another endpoint from `domains.ws`.
    fn rotates_endpoint(self) -> bool {
        matches!(self, Self::Handshake | Self::WorkerNotFound)
    }
}

/// What stopped one connection attempt, before reconnect policy is applied.
enum EndReason {
    /// The event receiver's owner went away.
    ReceiverDropped,
    /// The peer closed the stream.
    Eof,
    /// The peer sent a close frame.
    Close(Option<CloseFrame<'static>>),
    /// The inbound silence watchdog fired after this long.
    Silence(Duration),
    /// The server reported `3002 NOT_FOUND_WORKER`.
    WorkerNotFound,
    /// The HTTP upgrade failed; the detail is kept for the trace line.
    HandshakeFailed(String),
}

/// One ended connection attempt and what the supervisor should do next.
struct RunOutcome {
    kind: DisconnectKind,
    reason: String,
    reset_backoff: bool,
}

fn spawn_with_role(
    sess: Session,
    role: SocketRole,
    opts: SocketOptions,
) -> mpsc::UnboundedReceiver<WsEvent> {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut backoff = BACKOFF_BASE_SECS;
        let mut endpoint_idx = 0usize;
        // Task-owned cursor table (single-writer, no lock) preserved across reconnects.
        let mut queue_cursors: std::collections::HashMap<(u16, u8), Value> =
            std::collections::HashMap::new();
        loop {
            let outcome = run_once(&sess, &tx, endpoint_idx, role, &mut queue_cursors, opts).await;
            trace(format!("closed: {}", outcome.reason));
            if tx.is_closed() {
                break;
            }
            if outcome.kind.rotates_endpoint() {
                endpoint_idx = endpoint_idx.wrapping_add(1);
            }
            if outcome.reset_backoff {
                backoff = BACKOFF_BASE_SECS;
            }
            let delay = jittered_backoff(Duration::from_secs(backoff), jitter_factor());
            tokio::select! {
                _ = tx.closed() => break,
                _ = tokio::time::sleep(delay) => {}
            }
            backoff = (backoff * 2).min(BACKOFF_MAX_SECS);
        }
    });
    rx
}

/// What one connection attempt proved, for the reconnect policy.
struct ConnFacts {
    /// When the websocket handshake completed; `None` if it never did.
    connected_at: Option<Instant>,
    /// The server completed authentication.
    authed: bool,
    /// At least one frame arrived after authentication.
    first_inbound_after_auth: bool,
}

impl ConnFacts {
    /// How long the connection was actually up.
    fn stable_for(&self) -> Duration {
        self.connected_at.map(|at| at.elapsed()).unwrap_or_default()
    }
}

async fn run_once(
    sess: &Session,
    tx: &mpsc::UnboundedSender<WsEvent>,
    endpoint_idx: usize,
    role: SocketRole,
    queue_cursors: &mut std::collections::HashMap<(u16, u8), Value>,
    opts: SocketOptions,
) -> RunOutcome {
    let mut facts = ConnFacts {
        connected_at: None,
        authed: false,
        first_inbound_after_auth: false,
    };
    let end = run_connection(
        sess,
        tx,
        endpoint_idx,
        role,
        queue_cursors,
        opts,
        &mut facts,
    )
    .await;
    let (kind, reason) = classify_end(end);
    RunOutcome {
        kind,
        reason,
        reset_backoff: should_reset_backoff(
            facts.authed,
            facts.first_inbound_after_auth,
            facts.stable_for(),
        ),
    }
}

/// Map a connection's end to the reconnect policy.
fn classify_end(end: Result<EndReason>) -> (DisconnectKind, String) {
    match end {
        Ok(EndReason::WorkerNotFound) => (
            DisconnectKind::WorkerNotFound,
            format!("server {NOT_FOUND_WORKER_CODE} NOT_FOUND_WORKER"),
        ),
        Ok(EndReason::Close(Some(frame))) if is_worker_not_found(&frame) => {
            (DisconnectKind::WorkerNotFound, format!("close {frame:?}"))
        }
        Ok(EndReason::Close(c)) => (DisconnectKind::Other, format!("close {c:?}")),
        Ok(EndReason::Eof) => (DisconnectKind::Other, "eof".to_string()),
        Ok(EndReason::Silence(silent_for)) => (
            DisconnectKind::Other,
            format!("silence watchdog after {silent_for:?}"),
        ),
        Ok(EndReason::ReceiverDropped) => (DisconnectKind::Other, "receiver dropped".to_string()),
        Ok(EndReason::HandshakeFailed(detail)) => (DisconnectKind::Handshake, detail),
        Err(e) => (DisconnectKind::Other, format!("error: {e:#}")),
    }
}

/// Whether a close frame carries the `3002 NOT_FOUND_WORKER` shard signal.
fn is_worker_not_found(frame: &CloseFrame<'_>) -> bool {
    u16::from(frame.code) == NOT_FOUND_WORKER_CODE || frame.reason.contains("3002")
}

/// One websocket connection, from handshake to disconnect; records `facts` as it goes.
async fn run_connection(
    sess: &Session,
    tx: &mpsc::UnboundedSender<WsEvent>,
    endpoint_idx: usize,
    role: SocketRole,
    queue_cursors: &mut std::collections::HashMap<(u16, u8), Value>,
    opts: SocketOptions,
    facts: &mut ConnFacts,
) -> Result<EndReason> {
    let ping_interval = opts.ping_interval.unwrap_or(Duration::from_secs(PING_SECS));
    let url = build_url(sess, endpoint_idx);
    trace(format!("connect {url}"));

    let mut req = url.clone().into_client_request()?;
    {
        let h = req.headers_mut();
        if let Some(sek) = sess.zpw_sek.as_deref().filter(|s| !s.is_empty()) {
            h.insert(
                COOKIE,
                HeaderValue::from_str(&format!("zpw_sek={sek}; _zlang=vi"))?,
            );
            h.insert("zpw_sek", HeaderValue::from_str(sek)?);
        }
        h.insert(ORIGIN, HeaderValue::from_static("https://chat.zalo.me"));
        h.insert(USER_AGENT, HeaderValue::from_static(UA));
    }

    let (mut ws, resp) = match connect_async(req).await {
        Ok(pair) => pair,
        Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => {
            let mut detail = format!("handshake status {}", resp.status());
            for (k, v) in resp.headers() {
                detail.push_str(&format!("\n  {k}: {}", v.to_str().unwrap_or("<bin>")));
            }
            return Ok(EndReason::HandshakeFailed(detail));
        }
        Err(e) => return Err(e.into()),
    };
    trace(format!("handshake {}", resp.status()));
    let connected_at = Instant::now();
    facts.connected_at = Some(connected_at);
    let mut last_inbound = connected_at;
    let mut silence = std::pin::pin!(tokio::time::sleep_until(tokio::time::Instant::from_std(
        silence_deadline(last_inbound, ping_interval, last_inbound).deadline
    )));

    const MAX_PENDING_OUTBOUND: usize = 32;
    let mut cipher_key: Option<Vec<u8>> = None;
    let mut pending_outbound: Vec<Vec<u8>> = Vec::new();
    let mut req_id = 0u64;
    let mut ping = tokio::time::interval(ping_interval);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ping.tick().await; // consume the immediate first tick

    // A passive socket keeps its sender private: `_passive_tx` stays alive so `out_rx`
    // simply never yields, and the global outbound slot keeps pointing at the active socket.
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let (active_handle, _passive_tx) = match role {
        SocketRole::Active => (Some(register_active_connection(out_tx)), None),
        SocketRole::Passive => (None, Some(out_tx)),
    };
    loop {
        tokio::select! {
            // The owner dropped the receiver (account switched or removed): close the
            // connection instead of keeping a second session alive for that account.
            _ = tx.closed() => {
                return Ok(EndReason::ReceiverDropped);
            }
            _ = &mut silence => {
                return Ok(EndReason::Silence(last_inbound.elapsed()));
            }
            _ = ping.tick() => {
                if facts.authed {
                    let body = json!({ "eventId": now_ms() });
                    let f = encode_frame(CMD_PING, SUB_KEEP_CONNECTION, 1, Some(&body));
                    ws.send(Message::Binary(f.into())).await?;
                    trace("-> ping");
                }
            }
            Some(frame) = out_rx.recv() => {
                if facts.authed {
                    ws.send(Message::Binary(frame.into())).await?;
                    trace("-> outbound ws frame");
                } else if pending_outbound.len() < MAX_PENDING_OUTBOUND {
                    pending_outbound.push(frame);
                    trace("queued outbound ws frame until auth");
                } else {
                    trace("dropped outbound ws frame (pre-auth queue full)");
                }
            }
            incoming = ws.next() => {
                let Some(incoming) = incoming else {
                    return Ok(EndReason::Eof);
                };
                let incoming = incoming?;
                last_inbound = Instant::now();
                silence.as_mut().reset(tokio::time::Instant::from_std(
                    silence_deadline(last_inbound, ping_interval, last_inbound).deadline,
                ));
                if facts.authed {
                    facts.first_inbound_after_auth = true;
                }
                let buf = match incoming {
                    Message::Binary(b) => b,
                    Message::Text(t) => {
                        if trace_on() {
                            trace(format!("<- text {}", truncate(t.as_str(), 200)));
                        }
                        continue;
                    }
                    Message::Ping(p) => {
                        ws.send(Message::Pong(p)).await?;
                        continue;
                    }
                    Message::Close(c) => return Ok(EndReason::Close(c)),
                    _ => continue,
                };

                let Some((version, cmd, sub_cmd, envelope)) = decode_frame(&buf) else {
                    trace(format!("<- undecodable {} bytes", buf.len()));
                    continue;
                };

                let encrypt = envelope.get("encrypt").and_then(|v| v.as_u64()).unwrap_or(0) as u8;
                let err = envelope.get("error_code").and_then(|v| v.as_i64());
                // Formatting and serializing the envelope is only worth it when
                // tracing is on: sync frames can be hundreds of KB.
                if trace_on() {
                    trace(format!(
                        "<- v{version} cmd={cmd} sub={sub_cmd} enc={encrypt} err={err:?} {}",
                        truncate(&envelope.to_string(), 300)
                    ));
                }

                if err == Some(i64::from(NOT_FOUND_WORKER_CODE)) {
                    return Ok(EndReason::WorkerNotFound);
                }

                if cmd == CMD_AUTHEN {
                    if let Some(key) = envelope.get("key").and_then(|v| v.as_str()) {
                        if !key.is_empty() {
                            cipher_key = Some(B64.decode(key)?);
                            trace(format!(
                                "cipher key {} bytes",
                                cipher_key.as_ref().map(|k| k.len()).unwrap_or(0)
                            ));
                        }
                    }
                    let raw = envelope.get("data").and_then(|v| v.as_str()).unwrap_or_default();
                    let plain = decrypt_payload(cipher_key.as_deref(), encrypt, raw)?;
                    let text = String::from_utf8_lossy(&plain).into_owned();
                    if trace_on() {
                        trace(format!("auth body {}", truncate(&text, 1200)));
                    }
                    let auth: Value = serde_json::from_str(&text)?;
                    if auth.get("error_code").and_then(|v| v.as_i64()) != Some(0) {
                        return Err(anyhow!("auth rejected: {text}"));
                    }
                    facts.authed = true;
                    if let Some(handle) = active_handle.as_ref() {
                        handle.mark_authenticated();
                    }
                    let _ = tx.send(WsEvent { cmd, sub_cmd, version, payload: auth.clone() });

                    for (qcmd, qsub) in queues_from_auth(&auth) {
                        let id = format!("req_{req_id}");
                        req_id += 1;
                        let cursor = queue_cursors.get(&(qcmd, qsub));
                        ws.send(Message::Binary(
                            pull_frame_with_cursor(qcmd, qsub, &id, cursor).into(),
                        ))
                        .await?;
                        trace(format!("-> pull {qcmd}_{qsub} {id}"));
                    }
                    for queued in pending_outbound.drain(..) {
                        ws.send(Message::Binary(queued.into())).await?;
                        trace("-> flushed queued outbound ws frame");
                    }
                    continue;
                }

                let payload = if encrypt == 0 {
                    // `envelope` is not used after this point, so hand it over instead of cloning.
                    envelope
                } else {
                    match envelope.get("data").and_then(|v| v.as_str()) {
                        Some(d) => decrypt_payload(cipher_key.as_deref(), encrypt, d)
                            .ok()
                            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                            .unwrap_or_else(|| envelope.clone()),
                        None => envelope.clone(),
                    }
                };
                if let Some(cursor) = extract_queue_cursor(cmd, sub_cmd, &payload) {
                    queue_cursors.insert((cmd, sub_cmd), cursor);
                }
                if cmd == CMD_HAS_MSG {
                    if let (Some(qid), Some(ids)) = (
                        payload.pointer("/data/queueId").cloned(),
                        payload.pointer("/data/ids").cloned(),
                    ) {
                        let id = format!("req_{req_id}");
                        req_id += 1;
                        let get_req = json!({
                            "queueId": qid,
                            "ids": ids,
                            "lastId": "1",
                            "reqId": id,
                        });
                        let _ = ws
                            .send(Message::Binary(
                                encode_frame(CMD_GET_MSG, 0, 1, Some(&get_req)).into(),
                            ))
                            .await;
                        trace(format!("-> get_msg 570_0 {id}"));
                    }
                }
                if payload.pointer("/data/more").and_then(|v| v.as_i64()) == Some(1) {
                    let qkey = format!("{cmd}_{sub_cmd}");
                    let last_id = payload
                        .pointer("/data/lastActionId")
                        .or_else(|| payload.pointer(&format!("/data/queueStatus/{qkey}/lastId")))
                        .cloned()
                        .unwrap_or(json!(1));
                    let pre_ids = payload
                        .pointer(&format!("/data/queueStatus/{qkey}/ids"))
                        .cloned()
                        .unwrap_or_else(|| json!([]));
                    let id = format!("req_{req_id}");
                    req_id += 1;
                    let _ = ws
                        .send(Message::Binary(
                            pull_next_frame(cmd, sub_cmd, &id, last_id, pre_ids).into(),
                        ))
                        .await;
                    trace(format!("-> pull next {qkey} {id}"));
                }
                if cmd == CMD_SYNC_REQUEST
                    || cmd == CMD_SYNC_ACK_DELETE
                    || cmd == CMD_SYNC_MOBILE_WAKE_UP
                {
                    complete_sync_ack_from_payload(cmd, &payload);
                    crate::logger::log_sync(&format!("WS về cmd={cmd}: {}", payload.to_string().chars().take(400).collect::<String>()));
                }
                if tx.send(WsEvent { cmd, sub_cmd, version, payload }).is_err() {
                    return Ok(EndReason::ReceiverDropped);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

    #[test]
    fn silence_deadline_waits_before_the_window() {
        let start = Instant::now();
        let d = silence_deadline(
            start,
            Duration::from_secs(10),
            start + Duration::from_secs(29),
        );
        assert_eq!(d.deadline, start + Duration::from_secs(30));
        assert!(!d.expired);
    }

    #[test]
    fn silence_deadline_expires_at_the_window() {
        let start = Instant::now();
        let d = silence_deadline(
            start,
            Duration::from_secs(10),
            start + Duration::from_secs(30),
        );
        assert_eq!(d.deadline, start + Duration::from_secs(30));
        assert!(d.expired);
    }

    #[test]
    fn silence_deadline_expires_past_the_window() {
        let start = Instant::now();
        let d = silence_deadline(
            start,
            Duration::from_secs(10),
            start + Duration::from_secs(45),
        );
        assert_eq!(d.deadline, start + Duration::from_secs(30));
        assert!(d.expired);
    }

    #[test]
    fn silence_deadline_zero_interval_expires_immediately() {
        let start = Instant::now();
        let d = silence_deadline(start, Duration::ZERO, start);
        assert_eq!(d.deadline, start);
        assert!(d.expired);
    }

    #[test]
    fn silence_deadline_unrepresentable_window_expires() {
        let start = Instant::now();
        let d = silence_deadline(start, Duration::MAX, start);
        assert!(d.expired);
    }

    #[test]
    fn jittered_backoff_stays_within_bounds() {
        let base = Duration::from_secs(8);
        for factor in [
            0.0,
            0.1,
            0.25,
            0.5,
            0.75,
            0.9,
            1.0,
            -1.0,
            2.0,
            f64::NAN,
            f64::INFINITY,
        ] {
            let delay = jittered_backoff(base, factor);
            assert!(delay >= Duration::from_secs(6), "{factor}: {delay:?}");
            assert!(delay <= Duration::from_secs(10), "{factor}: {delay:?}");
        }
    }

    #[test]
    fn jittered_backoff_is_exact_at_the_injected_extremes() {
        let base = Duration::from_secs(2);
        assert_eq!(jittered_backoff(base, 0.0), Duration::from_millis(1500));
        assert_eq!(jittered_backoff(base, 0.5), base);
        assert_eq!(jittered_backoff(base, 1.0), Duration::from_millis(2500));
        assert_eq!(jittered_backoff(Duration::ZERO, 1.0), Duration::ZERO);
        assert_eq!(jittered_backoff(Duration::MAX, 1.0), Duration::MAX);
    }

    #[test]
    fn jittered_backoff_non_finite_factor_keeps_the_base() {
        assert_eq!(
            jittered_backoff(Duration::from_secs(3), f64::NAN),
            Duration::from_secs(3)
        );
    }

    #[test]
    fn backoff_resets_only_after_a_proven_session() {
        assert!(should_reset_backoff(true, true, Duration::ZERO));
        assert!(!should_reset_backoff(true, false, Duration::from_secs(59)));
        assert!(!should_reset_backoff(false, false, Duration::ZERO));
        assert!(!should_reset_backoff(true, false, Duration::from_secs(60)));
        assert!(should_reset_backoff(false, false, Duration::from_secs(61)));
    }

    #[test]
    fn endpoint_rotates_only_for_shard_or_handshake_failures() {
        assert!(DisconnectKind::Handshake.rotates_endpoint());
        assert!(DisconnectKind::WorkerNotFound.rotates_endpoint());
        assert!(!DisconnectKind::Other.rotates_endpoint());
    }

    #[test]
    fn close_frame_3002_is_worker_not_found() {
        let not_found = CloseFrame {
            code: CloseCode::Library(NOT_FOUND_WORKER_CODE),
            reason: "NOT_FOUND_WORKER".into(),
        };
        assert!(is_worker_not_found(&not_found));
        let normal = CloseFrame {
            code: CloseCode::Normal,
            reason: "bye".into(),
        };
        assert!(!is_worker_not_found(&normal));
    }
}
