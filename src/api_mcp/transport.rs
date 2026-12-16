//! Non-blocking stdio JSON-RPC 2.0, local HTTP REST, Streamable HTTP (`/mcp`), and SSE transports.
//!
//! Owned by the transport slice. The HTTP listener always binds `127.0.0.1` and requires the
//! `CTDOZLITE_API_TOKEN` Bearer token; MCP dispatch is delegated to [`super::protocol`].

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::scheduler;

use super::config::{constant_time_eq, is_group_thread_alias, normalize_thread_key, McpConfig};
use super::events::McpEvent;
use super::protocol::handle_mcp_message;
use super::runtime::{
    is_profile_access_denied_err, load_account_threads_on_store, AutoReplyRule, HistoryAccess,
    McpRuntime, PROFILE_ACCESS_ERROR, PROFILE_ACCESS_RPC_CODE,
};
use super::tools;

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const HTTP_READ_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_HTTP_REQUEST_BYTES: usize = 65_536;
const STDIO_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

fn parse_opt_bool(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

fn log_level_rank(level: &str) -> u8 {
    match level.to_ascii_lowercase().as_str() {
        "debug" => 0,
        "info" => 1,
        "notice" => 2,
        "warning" => 3,
        "error" => 4,
        "critical" => 5,
        "alert" => 6,
        "emergency" => 7,
        _ => 1,
    }
}

fn event_log_level(kind: &str) -> &'static str {
    match kind {
        "session_expired" => "warning",
        "status" => "notice",
        _ => "info",
    }
}

fn subscribed_uris_for_event(runtime: &McpRuntime, ev: &McpEvent) -> Vec<String> {
    let Ok(subs) = runtime.subscriptions.lock() else {
        return Vec::new();
    };
    if subs.is_empty() {
        return Vec::new();
    }

    let mut matched = Vec::new();
    if subs.contains("zalo://inbox/events") {
        matched.push("zalo://inbox/events".to_string());
    }
    if matches!(ev.kind.as_str(), "status" | "session_expired") && subs.contains("zalo://status") {
        matched.push("zalo://status".to_string());
    }
    if matches!(
        ev.kind.as_str(),
        "message" | "message_received" | "message_sent" | "file_done" | "messages_synced"
    ) && subs.contains("zalo://threads")
    {
        matched.push("zalo://threads".to_string());
    }
    if ev.kind == "scheduled_updated" && subs.contains("zalo://scheduled") {
        matched.push("zalo://scheduled".to_string());
    }
    if ev.kind == "autoreply_updated"
        && runtime.config.bound_thread.is_none()
        && subs.contains("zalo://autoreply")
    {
        matched.push("zalo://autoreply".to_string());
    }
    if let Some(ref tid) = ev.thread_id {
        let tid_norm = normalize_thread_key(tid);
        for uri in subs.iter() {
            if let Some(rest) = uri.strip_prefix("zalo://threads/") {
                let (target_base, query_opt) = match rest.split_once('?') {
                    Some((b, q)) => (b, Some(q)),
                    None => (rest, None),
                };
                if let Some(sub_tid) = target_base
                    .strip_suffix("/messages")
                    .or_else(|| target_base.strip_suffix("/attachments"))
                {
                    if sub_tid == tid || normalize_thread_key(sub_tid) == tid_norm {
                        let sub_explicit_group = query_opt.and_then(|q| {
                            q.split('&')
                                .filter_map(|p| p.split_once('='))
                                .find(|(k, _)| *k == "is_group")
                                .and_then(|(_, v)| parse_opt_bool(v))
                        });
                        let sub_is_group = if is_group_thread_alias(sub_tid) {
                            Some(true)
                        } else {
                            sub_explicit_group
                        };
                        let type_matches = match (sub_is_group, ev.is_group) {
                            (Some(sg), Some(eg)) => sg == eg,
                            (Some(true), None) => is_group_thread_alias(tid),
                            _ => true,
                        };
                        if type_matches {
                            matched.push(uri.clone());
                        }
                    }
                }
            }
        }
    }
    matched
}

/// Return `true` when a JSON-RPC item performs a mutating tool call under `--mcp-read-only`
/// classification (used to mark in-flight work that must not be aborted silently).
pub fn request_is_mutating(item: &Value) -> bool {
    let Some(method) = item.get("method").and_then(Value::as_str) else {
        return false;
    };
    if method != "tools/call" {
        return false;
    }
    let params = item.get("params");
    let tool_name = params
        .and_then(|p| p.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let args = params.and_then(|p| p.get("arguments"));
    let action = args
        .and_then(|a| a.get("action"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match tool_name {
        "zalo_status"
        | "zalo_validate_session"
        | "zalo_list_threads"
        | "zalo_list_friends"
        | "zalo_list_groups"
        | "zalo_get_group_info"
        | "zalo_find_user_by_phone"
        | "zalo_get_user_status"
        | "zalo_get_events"
        | "zalo_wait_for_events"
        | "zalo_search_stickers"
        | "zalo_list_attachments"
        | "zalo_search_messages" => false,
        "zalo_get_messages" => args
            .and_then(|a| a.get("sync_remote"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        "zalo_accounts" | "zalo_configure_autoreply" => !matches!(action, None | Some("list")),
        "zalo_manage_scheduled" => !matches!(action, Some("list")),
        "zalo_privacy" => !matches!(action, None | Some("status")),
        _ => true,
    }
}

/// Drive the MCP JSON-RPC 2.0 request loop over injected line channels.
///
/// Responses are written sequentially in request order so stdio output stays byte-compatible
/// with the legacy transport; `drain_timeout` bounds the wait for in-flight work at EOF.
///
/// # Errors
/// Returns an error only on fatal internal failures.
pub async fn run_mcp_stdio_with_channels(
    runtime: Arc<McpRuntime>,
    mut in_rx: tokio::sync::mpsc::Receiver<String>,
    out_tx: std::sync::mpsc::Sender<String>,
    drain_timeout: Duration,
) -> Result<()> {
    let mut drain_deadline: Option<tokio::time::Instant> = None;
    loop {
        let line = match drain_deadline {
            Some(deadline) => match tokio::time::timeout_at(deadline, in_rx.recv()).await {
                Ok(line) => line,
                Err(_) => return Ok(()),
            },
            None => in_rx.recv().await,
        };
        let Some(line) = line else {
            if drain_deadline.is_none() {
                drain_deadline = Some(tokio::time::Instant::now() + drain_timeout);
                continue;
            }
            return Ok(());
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Value>(trimmed) {
            Ok(req) => handle_mcp_message(&runtime, &req).await,
            Err(e) => Some(json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": { "code": -32700, "message": format!("Parse error: {e}") }
            })),
        };
        if let Some(r) = resp {
            let mut out = serde_json::to_string(&r)?;
            out.push('\n');
            if out_tx.send(out).is_err() {
                return Ok(());
            }
        }
        if drain_deadline.is_some() && in_rx.is_empty() {
            return Ok(());
        }
    }
}

/// Run the MCP JSON-RPC 2.0 server over process `stdin`/`stdout`.
///
/// # Errors
/// Returns an error if stdin/stdout cannot be read or written.
pub async fn run_mcp_stdio_server_with_runtime(runtime: Arc<McpRuntime>) -> Result<()> {
    if let Some(ref tid) = runtime.config.bound_thread {
        eprintln!("🔒 MCP bound to thread: {tid}");
    }
    if runtime.config.read_only {
        eprintln!("🔒 MCP read-only mode enabled");
    }
    let (in_tx, in_rx) = tokio::sync::mpsc::channel::<String>(64);
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<String>(64);
    let writer = tokio::spawn(async move {
        let mut stdout = std::io::stdout();
        while let Some(line) = out_rx.recv().await {
            if stdout.write_all(line.as_bytes()).is_err() {
                break;
            }
            if stdout.flush().is_err() {
                break;
            }
        }
    });
    let reader = tokio::task::spawn_blocking(move || {
        let stdin = std::io::stdin();
        for line_res in stdin.lock().lines() {
            match line_res {
                Ok(line) => {
                    if in_tx.blocking_send(line).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    let (sync_tx, sync_rx) = std::sync::mpsc::channel::<String>();
    let forwarder = tokio::task::spawn_blocking(move || {
        while let Ok(line) = sync_rx.recv() {
            if out_tx.blocking_send(line).is_err() {
                break;
            }
        }
    });
    let result = run_mcp_stdio_with_channels(runtime, in_rx, sync_tx, STDIO_DRAIN_TIMEOUT).await;
    reader.abort();
    let _ = forwarder.await;
    let _ = writer.await;
    result
}

/// Read an HTTP/1.x request head and full `Content-Length` body across fragmented TCP writes.
///
/// # Errors
/// Returns `(status_code, message)` (`400` or `413`) if the stream closes early, times out,
/// carries a malformed `Content-Length`, or exceeds [`MAX_HTTP_REQUEST_BYTES`].
pub async fn read_http_request<R: AsyncReadExt + Unpin>(
    stream: &mut R,
) -> std::result::Result<(String, String), (u16, &'static str)> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let mut header_end: Option<usize> = None;
    let mut content_len: usize = 0;

    loop {
        if let Some(end) = header_end {
            let needed = end + 4 + content_len;
            if buf.len() >= needed {
                let head = String::from_utf8_lossy(&buf[..end]).into_owned();
                let body = String::from_utf8_lossy(&buf[end + 4..needed]).into_owned();
                return Ok((head, body));
            }
        }

        let n = match tokio::time::timeout(std::time::Duration::from_secs(5), stream.read(&mut tmp))
            .await
        {
            Ok(Ok(n)) => n,
            Ok(Err(_)) | Err(_) => return Err((400, "Failed to read complete HTTP request")),
        };
        if n == 0 {
            return Err((400, "Unexpected EOF while reading HTTP request"));
        }
        if buf.len() + n > MAX_HTTP_REQUEST_BYTES {
            return Err((413, "Request entity too large"));
        }
        buf.extend_from_slice(&tmp[..n]);

        if header_end.is_none() {
            if let Some(end) = find_header_end(&buf) {
                let head = String::from_utf8_lossy(&buf[..end]).into_owned();
                let cl = parse_content_length(&head)?;
                if end + 4 + cl > MAX_HTTP_REQUEST_BYTES {
                    return Err((413, "Request entity too large"));
                }
                header_end = Some(end);
                content_len = cl;
            }
        }
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_content_length(head: &str) -> std::result::Result<usize, (u16, &'static str)> {
    for line in head.lines().skip(1) {
        if let Some((name, val)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                return val
                    .trim()
                    .parse::<usize>()
                    .map_err(|_| (400, "Invalid Content-Length header"));
            }
        }
    }
    Ok(0)
}

fn url_decode(s: &str) -> String {
    let mut bytes = Vec::with_capacity(s.len());
    let raw = s.as_bytes();
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'+' {
            bytes.push(b' ');
            i += 1;
        } else if raw[i] == b'%' && i + 2 < raw.len() {
            if let Ok(hex) = std::str::from_utf8(&raw[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    bytes.push(val);
                    i += 3;
                    continue;
                }
            }
            bytes.push(raw[i]);
            i += 1;
        } else {
            bytes.push(raw[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn parse_query_params(query: &str) -> HashMap<String, String> {
    query
        .split('&')
        .filter(|s| !s.is_empty())
        .filter_map(|kv| {
            let (k, v) = kv.split_once('=')?;
            Some((url_decode(k), url_decode(v)))
        })
        .collect()
}

fn mcp_response_is_profile_denied(resp: &Value) -> bool {
    resp.get("error")
        .and_then(|e| e.get("code"))
        .and_then(Value::as_i64)
        == Some(PROFILE_ACCESS_RPC_CODE)
}

fn normalize_send_body(mut v: Value) -> Value {
    if v.get("when").is_none() {
        if let Some(ts) = v.get("deliver_at") {
            v["when"] = json!(ts.to_string());
        }
    }
    v
}

fn map_tool_error_status(err: &Value) -> u16 {
    let msg = err.as_str().unwrap_or("");
    if msg.starts_with("wrong_thread:") {
        400
    } else if msg.contains(PROFILE_ACCESS_ERROR) {
        403
    } else {
        400
    }
}

fn tool_result_to_http(res: tools::ToolResult) -> (u16, Value) {
    if res.profile_access_denied {
        return (403, json!({ "error": PROFILE_ACCESS_ERROR }));
    }
    let status = res.http_status_override.unwrap_or(if res.is_error {
        map_tool_error_status(&res.json_payload.get("error").cloned().unwrap_or_default())
    } else {
        200
    });
    (status, res.json_payload)
}

/// Handle a REST API request and return `(status_code, json_body)`.
///
/// The route table of the legacy server stays stable; mutating routes are denied under
/// `--mcp-read-only` and every route goes through the same tool/runtime seams as MCP.
///
/// App Lock gates the whole REST surface at this shared entry (HTTP 423 with the
/// standard `app_locked:` text, matching the SSE gate), covering the routes that
/// read state directly instead of dispatching through `execute_tool`. The legacy
/// `POST /api/v1/mcp` JSON-RPC route is exempt here so its denial keeps the
/// protocol `app_locked` error envelope from `handle_mcp_message`.
pub async fn handle_rest_request_with_runtime(
    runtime: &Arc<McpRuntime>,
    method: &str,
    target: &str,
    body: &str,
) -> (u16, Value) {
    let (path, query_str) = target.split_once('?').unwrap_or((target, ""));
    let query_params = parse_query_params(query_str);

    let is_legacy_mcp_post = method == "POST" && path == "/api/v1/mcp";
    if !is_legacy_mcp_post {
        if let Err(e) = runtime.check_app_unlocked() {
            return (423, json!({ "error": e }));
        }
    }

    match (method, path) {
        ("GET", "/api/v1/status") | ("GET", "/health") | ("GET", "/api/v1/health") => {
            tool_result_to_http(tools::execute_tool(runtime, "zalo_status", &json!({})).await)
        }
        ("GET", "/api/v1/events") => {
            let since = query_params
                .get("since_cursor")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            let limit = query_params
                .get("limit")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(100);
            let bound_hint = if runtime.config.bound_thread.is_some() {
                match runtime.resolve_bound_thread_is_group().await {
                    Ok(hint) => hint,
                    Err(e) => return (400, json!({ "ok": false, "error": e })),
                }
            } else {
                None
            };
            let (events, latest_cursor) =
                runtime
                    .events
                    .events_since_filtered(since, None, None, limit, |ev| {
                        runtime.is_event_permitted(ev, bound_hint)
                    });
            (
                200,
                json!({
                    "ok": true,
                    "events": events,
                    "next_cursor": latest_cursor,
                    "latest_cursor": latest_cursor,
                }),
            )
        }
        ("GET", "/api/v1/threads") => {
            let limit = query_params
                .get("limit")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(100);
            tool_result_to_http(
                tools::execute_tool(runtime, "zalo_list_threads", &json!({ "limit": limit })).await,
            )
        }
        ("GET", p) if p.starts_with("/api/v1/threads/") && p.ends_with("/messages") => {
            let tid = p
                .trim_start_matches("/api/v1/threads/")
                .trim_end_matches("/messages")
                .trim_matches('/');
            let limit = query_params
                .get("limit")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(100);
            tool_result_to_http(
                tools::execute_tool(
                    runtime,
                    "zalo_get_messages",
                    &json!({ "thread_id": tid, "limit": limit }),
                )
                .await,
            )
        }
        ("GET", "/api/v1/search") => {
            let q = query_params.get("q").cloned().unwrap_or_default();
            let limit = query_params
                .get("limit")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(50);
            tool_result_to_http(
                tools::execute_tool(
                    runtime,
                    "zalo_search_messages",
                    &json!({ "query": q, "limit": limit }),
                )
                .await,
            )
        }
        ("POST", "/api/v1/messages/send") | ("POST", "/api/v1/send") => {
            if let Err(e) = runtime.config.check_write_allowed("messages/send") {
                return (403, json!({ "error": e }));
            }
            let payload: Value = serde_json::from_str(body).unwrap_or_else(|_| json!({}));
            tool_result_to_http(tools::execute_tool(runtime, "zalo_send_message", &payload).await)
        }
        ("GET", "/api/v1/attachments") => {
            let mut args = serde_json::Map::new();
            for (k, v) in &query_params {
                let typed = match k.as_str() {
                    "is_group" => match parse_opt_bool(v) {
                        Some(b) => json!(b),
                        None => json!(v),
                    },
                    "limit" | "offset" => match v.trim().parse::<u64>() {
                        Ok(n) => json!(n),
                        Err(_) => json!(v),
                    },
                    _ => json!(v),
                };
                args.insert(k.clone(), typed);
            }
            tool_result_to_http(
                tools::execute_tool(runtime, "zalo_list_attachments", &Value::Object(args)).await,
            )
        }
        ("POST", "/api/v1/messages/schedule") | ("POST", "/api/v1/schedule") => {
            if let Err(e) = runtime.config.check_write_allowed("messages/schedule") {
                return (403, json!({ "error": e }));
            }
            let payload: Value = serde_json::from_str(body).unwrap_or_else(|_| json!({}));
            let normalized = normalize_send_body(payload);
            tool_result_to_http(
                tools::execute_tool(runtime, "zalo_schedule_message", &normalized).await,
            )
        }
        ("GET", "/api/v1/scheduled") => {
            let tid = query_params.get("thread_id").cloned();
            let ctx = runtime.snapshot_session_context().await;
            let bound_hint = if runtime.config.bound_thread.is_some() {
                match runtime.resolve_bound_thread_is_group_for_ctx(&ctx).await {
                    Ok(hint) => hint,
                    Err(e) if e == PROFILE_ACCESS_ERROR => {
                        return (403, json!({ "error": PROFILE_ACCESS_ERROR }))
                    }
                    Err(e) => return (400, json!({ "ok": false, "error": e })),
                }
            } else {
                None
            };
            match runtime
                .with_history_for_ctx(&ctx, HistoryAccess::ReadScheduled, move |store, _| {
                    scheduler::list_pending_scheduled_on(&store.conn, tid.as_deref())
                })
                .await
            {
                Ok(list) => {
                    let filtered: Vec<_> = list
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|item| {
                            runtime.config.is_thread_allowed_typed(
                                &item.thread_id,
                                item.is_group,
                                bound_hint,
                            )
                        })
                        .collect();
                    (200, json!({ "ok": true, "scheduled": filtered }))
                }
                Err(error) if is_profile_access_denied_err(&error) => {
                    (403, json!({ "error": PROFILE_ACCESS_ERROR }))
                }
                Err(error) => (500, json!({ "ok": false, "error": error.to_string() })),
            }
        }
        ("DELETE", p) if p.starts_with("/api/v1/scheduled/") => {
            if let Err(e) = runtime.config.check_write_allowed("scheduled/cancel") {
                return (403, json!({ "ok": false, "error": e }));
            }
            let id_str = p.trim_start_matches("/api/v1/scheduled/").trim();
            let Ok(id) = id_str.parse::<i64>() else {
                return (400, json!({ "ok": false, "error": "Invalid scheduled id" }));
            };
            let ctx = runtime.snapshot_session_context().await;
            let bound_hint = if runtime.config.bound_thread.is_some() {
                match runtime.resolve_bound_thread_is_group_for_ctx(&ctx).await {
                    Ok(hint) => hint,
                    Err(e) if e == PROFILE_ACCESS_ERROR => {
                        return (403, json!({ "error": PROFILE_ACCESS_ERROR }))
                    }
                    Err(e) => return (400, json!({ "ok": false, "error": e })),
                }
            } else {
                None
            };
            enum ScheduledCancelOutcome {
                Cancelled,
                NotFoundOrDisallowed,
                Sending,
            }
            let cfg = runtime.config.clone();
            match runtime
                .with_history_for_ctx(&ctx, HistoryAccess::WriteScheduled, move |store, _| {
                    let items = scheduler::list_pending_scheduled_on(&store.conn, None)?;
                    let Some(item) = items.into_iter().find(|item| item.id == id) else {
                        return Ok(ScheduledCancelOutcome::NotFoundOrDisallowed);
                    };
                    if !cfg.is_thread_allowed_typed(&item.thread_id, item.is_group, bound_hint) {
                        return Ok(ScheduledCancelOutcome::NotFoundOrDisallowed);
                    }
                    if item.status == "sending" {
                        return Ok(ScheduledCancelOutcome::Sending);
                    }
                    let cancelled = scheduler::cancel_scheduled_message_on(&store.conn, id)?;
                    Ok(if cancelled {
                        ScheduledCancelOutcome::Cancelled
                    } else {
                        ScheduledCancelOutcome::NotFoundOrDisallowed
                    })
                })
                .await
            {
                Ok(Some(ScheduledCancelOutcome::Cancelled)) => {
                    (200, json!({ "ok": true, "cancelled": true }))
                }
                Ok(Some(ScheduledCancelOutcome::NotFoundOrDisallowed)) => {
                    (200, json!({ "ok": true, "cancelled": false }))
                }
                Ok(Some(ScheduledCancelOutcome::Sending)) => (
                    400,
                    json!({
                        "ok": false,
                        "error": "Tin nhắn hẹn giờ đang được gửi, không thể hủy"
                    }),
                ),
                Ok(None) => (
                    400,
                    json!({ "ok": false, "error": "Chưa đăng nhập phiên Zalo" }),
                ),
                Err(error) if is_profile_access_denied_err(&error) => {
                    (403, json!({ "error": PROFILE_ACCESS_ERROR }))
                }
                Err(error) => (500, json!({ "ok": false, "error": error.to_string() })),
            }
        }
        ("GET", "/api/v1/autoreply") => {
            if runtime.config.bound_thread.is_some() {
                return (
                    403,
                    json!({
                        "ok": false,
                        "error": "wrong_thread: autoreply is global-only (run unbound --mcp)"
                    }),
                );
            }
            (
                200,
                json!({ "ok": true, "rules": super::runtime::load_autoreply_rules() }),
            )
        }
        ("DELETE", "/api/v1/autoreply") => {
            if runtime.config.bound_thread.is_some() {
                return (
                    403,
                    json!({
                        "ok": false,
                        "error": "wrong_thread: autoreply is global-only (run unbound --mcp)"
                    }),
                );
            }
            if let Err(e) = runtime.config.check_write_allowed("autoreply/clear") {
                return (403, json!({ "ok": false, "error": e }));
            }
            match super::runtime::save_autoreply_rules(&[]) {
                Ok(()) => (200, json!({ "ok": true, "rules": [] })),
                Err(e) => (500, json!({ "ok": false, "error": e.to_string() })),
            }
        }
        ("POST", "/api/v1/autoreply") => {
            if runtime.config.bound_thread.is_some() {
                return (
                    403,
                    json!({
                        "ok": false,
                        "error": "wrong_thread: autoreply is global-only (run unbound --mcp)"
                    }),
                );
            }
            if let Err(e) = runtime.config.check_write_allowed("autoreply/save") {
                return (403, json!({ "ok": false, "error": e }));
            }
            let payload: Value = serde_json::from_str(body).unwrap_or_else(|_| json!({}));
            if let Some(arr) = payload.get("rules").and_then(Value::as_array) {
                let rules: Vec<AutoReplyRule> = arr
                    .iter()
                    .filter_map(|v| serde_json::from_value(v.clone()).ok())
                    .collect();
                match super::runtime::save_autoreply_rules(&rules) {
                    Ok(()) => (200, json!({ "ok": true, "rules": rules })),
                    Err(e) => (500, json!({ "ok": false, "error": e.to_string() })),
                }
            } else {
                tool_result_to_http(
                    tools::execute_tool(runtime, "zalo_configure_autoreply", &payload).await,
                )
            }
        }
        ("GET", "/api/v1/export") => {
            if runtime.config.bound_thread.is_some() {
                return (
                    403,
                    json!({
                        "ok": false,
                        "error": "wrong_thread: export is global-only (run unbound --mcp)"
                    }),
                );
            }
            let ctx = runtime.snapshot_session_context().await;
            let result = runtime
                .with_history_for_ctx(&ctx, HistoryAccess::ReadMessages, |store, uin| {
                    Ok((
                        load_account_threads_on_store(uin, store, 1000),
                        scheduler::list_pending_scheduled_on(&store.conn, None).unwrap_or_default(),
                    ))
                })
                .await;
            let (mut threads, mut scheduled) = match result {
                Err(error) if is_profile_access_denied_err(&error) => {
                    return (403, json!({ "error": PROFILE_ACCESS_ERROR }))
                }
                _ => result.ok().flatten().unwrap_or_default(),
            };
            threads.retain(|t| {
                runtime
                    .config
                    .is_thread_allowed_typed(&t.id, t.is_group, None)
            });
            scheduled.retain(|item| {
                runtime
                    .config
                    .is_thread_allowed_typed(&item.thread_id, item.is_group, None)
            });
            let autoreply = super::runtime::load_autoreply_rules();
            (
                200,
                json!({
                    "ok": true,
                    "exported_at": crate::login::unix_now(),
                    "version": env!("CARGO_PKG_VERSION"),
                    "threads": threads,
                    "scheduled_messages": scheduled,
                    "autoreply_rules": autoreply,
                }),
            )
        }
        ("POST", "/api/v1/mcp") => match serde_json::from_str::<Value>(body) {
            Ok(req) => match handle_mcp_message(runtime, &req).await {
                Some(resp) if mcp_response_is_profile_denied(&resp) => (403, resp),
                Some(resp) => (200, resp),
                None => (202, json!({ "ok": true })),
            },
            Err(e) => (
                400,
                json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": format!("Invalid JSON: {e}") }
                }),
            ),
        },
        _ => (
            404,
            json!({
                "ok": false,
                "error": format!("Endpoint not found: {method} {path}"),
                "available_endpoints": [
                    "GET /api/v1/status",
                    "GET /api/v1/health",
                    "GET /api/v1/threads",
                    "GET /api/v1/threads/{id}/messages",
                    "GET /api/v1/search?q=<keyword>",
                    "GET /api/v1/attachments",
                    "GET /api/v1/events",
                    "POST /api/v1/messages/send",
                    "POST /api/v1/send",
                    "POST /api/v1/messages/schedule",
                    "POST /api/v1/schedule",
                    "GET /api/v1/scheduled",
                    "DELETE /api/v1/scheduled/{id}",
                    "GET /api/v1/autoreply",
                    "POST /api/v1/autoreply",
                    "DELETE /api/v1/autoreply",
                    "GET /api/v1/export",
                    "GET /api/v1/mcp/events",
                    "POST /api/v1/mcp"
                ]
            }),
        ),
    }
}

struct ParsedHttpRequest {
    method: String,
    target: String,
    headers: HashMap<String, String>,
    body: String,
}

enum HttpReadError {
    Closed,
    Status(u16, String),
}

fn is_http_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

async fn read_http_request_full<S: AsyncRead + Unpin>(
    stream: &mut S,
) -> std::result::Result<ParsedHttpRequest, HttpReadError> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];

    let header_end = loop {
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        if buf.len() >= MAX_HEADER_BYTES {
            return Err(HttpReadError::Status(
                431,
                "Header HTTP vượt quá giới hạn 64 KiB".into(),
            ));
        }
        let n = match tokio::time::timeout(HTTP_READ_TIMEOUT, stream.read(&mut tmp)).await {
            Ok(Ok(n)) => n,
            Ok(Err(_)) | Err(_) => {
                if buf.is_empty() {
                    return Err(HttpReadError::Closed);
                }
                return Err(HttpReadError::Status(
                    408,
                    "Hết thời gian đọc HTTP request".into(),
                ));
            }
        };
        if n == 0 {
            if buf.is_empty() {
                return Err(HttpReadError::Closed);
            }
            return Err(HttpReadError::Status(
                400,
                "HTTP request bị ngắt giữa chừng".into(),
            ));
        }
        buf.extend_from_slice(&tmp[..n]);
    };

    if header_end > MAX_HEADER_BYTES {
        return Err(HttpReadError::Status(
            431,
            "Header HTTP vượt quá giới hạn 64 KiB".into(),
        ));
    }

    let head_str = std::str::from_utf8(&buf[..header_end])
        .map_err(|_| HttpReadError::Status(400, "Header HTTP không phải UTF-8 hợp lệ".into()))?;
    let mut lines = head_str.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| HttpReadError::Status(400, "Thiếu HTTP request line".into()))?;
    if request_line.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(HttpReadError::Status(
            400,
            "HTTP request line chứa ký tự điều khiển không hợp lệ".into(),
        ));
    }
    let mut parts = request_line.split(' ');
    let method = parts
        .next()
        .filter(|m| !m.is_empty() && m.bytes().all(is_http_tchar))
        .ok_or_else(|| HttpReadError::Status(400, "HTTP method không hợp lệ".into()))?
        .to_string();
    let target = parts
        .next()
        .filter(|t| t.starts_with('/') && !t.bytes().any(|b| b <= 0x20 || b == 0x7f))
        .ok_or_else(|| HttpReadError::Status(400, "HTTP request target không hợp lệ".into()))?
        .to_string();
    let version = parts
        .next()
        .filter(|v| matches!(*v, "HTTP/1.1" | "HTTP/1.0"))
        .ok_or_else(|| HttpReadError::Status(400, "Phiên bản HTTP không hợp lệ".into()))?;
    let _ = version;
    if parts.next().is_some() {
        return Err(HttpReadError::Status(
            400,
            "HTTP request line chứa quá nhiều thành phần".into(),
        ));
    }

    let mut headers = HashMap::new();
    for line in lines {
        if line.is_empty() {
            return Err(HttpReadError::Status(
                400,
                "Header HTTP chứa dòng trống không hợp lệ".into(),
            ));
        }
        if line.bytes().any(|b| (b < 0x20 && b != b'\t') || b == 0x7f) {
            return Err(HttpReadError::Status(
                400,
                "Header HTTP chứa ký tự điều khiển/CR/LF không hợp lệ".into(),
            ));
        }
        let Some((k, v)) = line.split_once(':') else {
            return Err(HttpReadError::Status(
                400,
                "Header HTTP thiếu dấu ':'".into(),
            ));
        };
        if k.is_empty() || !k.bytes().all(is_http_tchar) {
            return Err(HttpReadError::Status(
                400,
                "Tên header HTTP không hợp lệ".into(),
            ));
        }
        let key_low = k.to_ascii_lowercase();
        if key_low == "transfer-encoding" {
            return Err(HttpReadError::Status(
                501,
                "Không hỗ trợ Transfer-Encoding".into(),
            ));
        }
        if matches!(
            key_low.as_str(),
            "content-length" | "host" | "authorization" | "origin" | "mcp-session-id"
        ) && headers.contains_key(&key_low)
        {
            return Err(HttpReadError::Status(
                400,
                format!("Header nhạy cảm bị lặp: {key_low}"),
            ));
        }
        let val = v.trim_matches(|c| c == ' ' || c == '\t').to_string();
        headers.insert(key_low, val);
    }

    let content_length = if let Some(cl_raw) = headers.get("content-length") {
        if cl_raw.is_empty() || !cl_raw.bytes().all(|b| b.is_ascii_digit()) {
            return Err(HttpReadError::Status(
                400,
                "Content-Length không hợp lệ".into(),
            ));
        }
        let len = cl_raw
            .parse::<usize>()
            .map_err(|_| HttpReadError::Status(400, "Content-Length không hợp lệ".into()))?;
        if len > MAX_BODY_BYTES {
            return Err(HttpReadError::Status(
                413,
                format!("Nội dung vượt quá giới hạn {MAX_BODY_BYTES} byte"),
            ));
        }
        len
    } else {
        0
    };

    let body_start = header_end + 4;
    let total_needed = body_start + content_length;
    while buf.len() < total_needed {
        let remaining_cap = total_needed - buf.len();
        let read_limit = tmp.len().min(remaining_cap.max(1));
        let n = match tokio::time::timeout(HTTP_READ_TIMEOUT, stream.read(&mut tmp[..read_limit]))
            .await
        {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => {
                return Err(HttpReadError::Status(
                    400,
                    "Thiếu dữ liệu body theo Content-Length".into(),
                ));
            }
            Ok(Ok(n)) => n,
        };
        buf.extend_from_slice(&tmp[..n]);
    }

    let body = String::from_utf8(buf[body_start..total_needed].to_vec())
        .map_err(|_| HttpReadError::Status(400, "Body HTTP không phải UTF-8 hợp lệ".into()))?;

    Ok(ParsedHttpRequest {
        method,
        target,
        headers,
        body,
    })
}

fn is_localhost_host_header(host_val: &str) -> bool {
    let trimmed = host_val.trim();
    if trimmed.is_empty()
        || trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f)
        || trimmed.contains(['@', '/', '?', '#', '\\'])
    {
        return false;
    }
    let (host_part, port_opt) = if let Some(rest) = trimmed.strip_prefix('[') {
        let Some((inside, after)) = rest.split_once(']') else {
            return false;
        };
        let port = if after.is_empty() {
            None
        } else if let Some(p) = after.strip_prefix(':') {
            Some(p)
        } else {
            return false;
        };
        (inside, port)
    } else if let Some((h, p)) = trimmed.split_once(':') {
        if h.contains(':') {
            return false;
        }
        (h, Some(p))
    } else {
        (trimmed, None)
    };
    if let Some(p) = port_opt {
        if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        if p.parse::<u16>().ok().filter(|n| *n > 0).is_none() {
            return false;
        }
    }
    matches!(
        host_part.to_ascii_lowercase().as_str(),
        "127.0.0.1" | "localhost" | "::1"
    )
}

fn is_bearer_authorized(headers: &HashMap<String, String>, expected_token: &str) -> bool {
    let expected = expected_token.trim();
    if expected.is_empty() {
        return false;
    }
    let Some(auth) = headers.get("authorization") else {
        return false;
    };
    let trimmed = auth.trim();
    let Some(prefix) = trimmed.get(..6) else {
        return false;
    };
    if !prefix.eq_ignore_ascii_case("bearer") {
        return false;
    }
    let Some(rest) = trimmed.get(6..) else {
        return false;
    };
    if !rest.starts_with([' ', '\t']) {
        return false;
    }
    let provided = rest.trim();
    !provided.is_empty() && constant_time_eq(provided.as_bytes(), expected.as_bytes())
}

fn local_cors_origin(headers: &HashMap<String, String>) -> Option<String> {
    let origin = headers.get("origin")?.trim();
    let (scheme, authority) = if let Some(rest) = origin.strip_prefix("http://") {
        ("http://", rest)
    } else {
        let rest = origin.strip_prefix("https://")?;
        ("https://", rest)
    };
    if is_localhost_host_header(authority) {
        Some(format!("{scheme}{authority}"))
    } else {
        None
    }
}

fn mcp_request_contains_initialize(raw: &Value) -> bool {
    match raw {
        Value::Object(obj) => obj.get("method").and_then(Value::as_str) == Some("initialize"),
        Value::Array(items) => {
            !items.is_empty()
                && items
                    .iter()
                    .any(|it| it.get("method").and_then(Value::as_str) == Some("initialize"))
        }
        _ => false,
    }
}

fn mcp_response_has_success(resp: &Option<Value>) -> bool {
    match resp {
        Some(Value::Object(obj)) => obj.get("result").is_some(),
        Some(Value::Array(arr)) => arr.iter().any(|item| item.get("result").is_some()),
        _ => false,
    }
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        408 => "Request Timeout",
        413 => "Payload Too Large",
        423 => "Locked",
        431 => "Request Header Fields Too Large",
        501 => "Not Implemented",
        _ => "Internal Server Error",
    }
}

async fn write_http_response<S: AsyncWrite + Unpin>(
    stream: &mut S,
    status: u16,
    body_bytes: &[u8],
    extra_headers: &[(&str, &str)],
    cors_origin: Option<&str>,
) {
    let mut head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n",
        reason_phrase(status),
        body_bytes.len()
    );
    for (k, v) in extra_headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    if let Some(origin) = cors_origin {
        head.push_str(&format!(
            "Access-Control-Allow-Origin: {origin}\r\nVary: Origin\r\n"
        ));
        if extra_headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("Mcp-Session-Id"))
        {
            head.push_str("Access-Control-Expose-Headers: Mcp-Session-Id\r\n");
        }
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes()).await;
    if !body_bytes.is_empty() {
        let _ = stream.write_all(body_bytes).await;
    }
    let _ = stream.flush().await;
}

async fn write_sse_chunk<W: AsyncWrite + Unpin>(
    stream: &mut W,
    bytes: &[u8],
    shut: &mut tokio::sync::watch::Receiver<bool>,
    session_closed: &mut tokio::sync::watch::Receiver<bool>,
) -> bool {
    if *shut.borrow() || *session_closed.borrow() {
        return false;
    }
    let write_fut = tokio::time::timeout(Duration::from_secs(10), async {
        stream.write_all(bytes).await?;
        stream.flush().await
    });
    tokio::pin!(write_fut);
    loop {
        tokio::select! {
            _ = shut.changed() => {
                if *shut.borrow() {
                    return false;
                }
            }
            _ = session_closed.changed() => {
                if *session_closed.borrow() {
                    return false;
                }
            }
            res = &mut write_fut => {
                return matches!(res, Ok(Ok(())));
            }
        }
    }
}

/// Write one permitted event to an SSE stream as resource-update, event, and log frames.
///
/// Returns `false` when the stream, runtime shutdown, or session closure stops the write;
/// callers treat that as the end of the SSE connection.
async fn write_sse_event<S: AsyncWrite + Unpin>(
    stream: &mut S,
    runtime: &Arc<McpRuntime>,
    ev: &McpEvent,
    shut: &mut tokio::sync::watch::Receiver<bool>,
    session_closed: &mut tokio::sync::watch::Receiver<bool>,
) -> bool {
    for uri in subscribed_uris_for_event(runtime, ev) {
        let upd = json!({
            "jsonrpc": "2.0",
            "method": "notifications/resources/updated",
            "params": { "uri": uri },
        });
        let sse_upd = format!("id: {}\nevent: message\ndata: {upd}\n\n", ev.cursor);
        if !write_sse_chunk(stream, sse_upd.as_bytes(), shut, session_closed).await {
            return false;
        }
    }
    let payload = json!({
        "jsonrpc": "2.0",
        "method": "notifications/zalo/event",
        "params": ev,
    });
    let data_line = payload.to_string();
    let sse = format!("id: {}\nevent: message\ndata: {data_line}\n\n", ev.cursor);
    if !write_sse_chunk(stream, sse.as_bytes(), shut, session_closed).await {
        return false;
    }
    let ev_level = event_log_level(&ev.kind);
    let min_level = runtime
        .log_level
        .lock()
        .map(|l| l.to_string())
        .unwrap_or_else(|_| "info".into());
    if log_level_rank(ev_level) >= log_level_rank(&min_level) && ev.kind != "status" {
        let notif = json!({
            "jsonrpc": "2.0",
            "method": "notifications/message",
            "params": {
                "level": ev_level,
                "logger": "ctdozlite",
                "data": ev,
            }
        });
        let sse_log = format!("event: message\ndata: {notif}\n\n");
        if !write_sse_chunk(stream, sse_log.as_bytes(), shut, session_closed).await {
            return false;
        }
    }
    true
}

async fn stream_sse_events<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    mut stream: S,
    runtime: Arc<McpRuntime>,
    session_id: String,
    mut session_closed_rx: tokio::sync::watch::Receiver<bool>,
    cors_origin: Option<String>,
) {
    let mut ev_rx = runtime.events.subscribe();
    let mut last_cursor = runtime.events.latest_cursor().saturating_sub(1);
    let mut shut = runtime.subscribe_shutdown();
    if *shut.borrow() || *session_closed_rx.borrow() || runtime.is_app_locked() {
        return;
    }

    let mut head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\nMcp-Session-Id: {session_id}\r\n"
    );
    if let Some(ref origin) = cors_origin {
        head.push_str(&format!(
            "Access-Control-Allow-Origin: {origin}\r\nAccess-Control-Expose-Headers: Mcp-Session-Id\r\nVary: Origin\r\n"
        ));
    }
    head.push_str("\r\n");
    if !write_sse_chunk(
        &mut stream,
        head.as_bytes(),
        &mut shut,
        &mut session_closed_rx,
    )
    .await
    {
        return;
    }
    let init_frame = ": ctdozlite-mcp stream ready\nevent: endpoint\ndata: /mcp\n\n";
    if !write_sse_chunk(
        &mut stream,
        init_frame.as_bytes(),
        &mut shut,
        &mut session_closed_rx,
    )
    .await
    {
        return;
    }

    let mut keepalive = tokio::time::interval(Duration::from_secs(15));
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    keepalive.tick().await;

    let mut lock_check = tokio::time::interval(Duration::from_millis(250));
    lock_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    lock_check.tick().await;

    loop {
        tokio::select! {
            _ = shut.changed() => {
                if *shut.borrow() {
                    break;
                }
            }
            _ = session_closed_rx.changed() => {
                if *session_closed_rx.borrow() {
                    break;
                }
            }
            _ = lock_check.tick() => {
                if runtime.is_app_locked() {
                    break;
                }
            }
            _ = keepalive.tick() => {
                if runtime.is_app_locked() {
                    break;
                }
                if !write_sse_chunk(&mut stream, b": keepalive\n\n", &mut shut, &mut session_closed_rx).await {
                    break;
                }
            }
            recv_res = ev_rx.recv() => {
                match recv_res {
                    Ok(ev) => {
                        if runtime.is_app_locked() {
                            break;
                        }
                        if ev.cursor <= last_cursor {
                            continue;
                        }
                        last_cursor = ev.cursor;
                        let bound_hint = if runtime.config.bound_thread.is_some() {
                            match runtime.resolve_bound_thread_is_group().await {
                                Ok(h) => h,
                                Err(_) => continue,
                            }
                        } else {
                            None
                        };
                        if !runtime.is_event_permitted(&ev, bound_hint) {
                            continue;
                        }
                        if !write_sse_event(
                            &mut stream,
                            &runtime,
                            &ev,
                            &mut shut,
                            &mut session_closed_rx,
                        )
                        .await
                        {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        if runtime.is_app_locked() {
                            break;
                        }
                        let bound_hint = if runtime.config.bound_thread.is_some() {
                            match runtime.resolve_bound_thread_is_group().await {
                                Ok(h) => h,
                                Err(_) => continue,
                            }
                        } else {
                            None
                        };
                        let mut replay_failed = false;
                        loop {
                            let (replay, latest) = runtime.events.events_since_filtered(
                                last_cursor,
                                None,
                                None,
                                200,
                                |ev| runtime.is_event_permitted(ev, bound_hint),
                            );
                            if replay.is_empty() {
                                last_cursor = latest.max(last_cursor);
                                break;
                            }
                            for ev in &replay {
                                if ev.cursor <= last_cursor {
                                    continue;
                                }
                                last_cursor = ev.cursor;
                                if !write_sse_event(
                                    &mut stream,
                                    &runtime,
                                    ev,
                                    &mut shut,
                                    &mut session_closed_rx,
                                )
                                .await
                                {
                                    replay_failed = true;
                                    break;
                                }
                            }
                            if replay_failed || last_cursor >= latest {
                                break;
                            }
                        }
                        if replay_failed {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
}

/// Process a single HTTP REST, Streamable HTTP (`/mcp`), or SSE connection over any async
/// byte stream (used by both the TCP listener and in-memory duplex transport tests).
pub async fn handle_http_stream<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    rt: Arc<McpRuntime>,
    mut stream: S,
) {
    let req = match read_http_request_full(&mut stream).await {
        Ok(r) => r,
        Err(HttpReadError::Closed) => return,
        Err(HttpReadError::Status(code, msg)) => {
            let body = json!({ "error": msg }).to_string();
            write_http_response(&mut stream, code, body.as_bytes(), &[], None).await;
            return;
        }
    };

    let cors = local_cors_origin(&req.headers);

    let host_ok = req
        .headers
        .get("host")
        .is_some_and(|h| is_localhost_host_header(h));
    if !host_ok {
        let body = json!({
            "error": "Từ chối Host header không phải localhost (bảo vệ DNS rebinding)"
        })
        .to_string();
        write_http_response(&mut stream, 403, body.as_bytes(), &[], cors.as_deref()).await;
        return;
    }

    if req.headers.contains_key("origin") && cors.is_none() {
        let body = json!({
            "error": "Từ chối Origin header không hợp lệ (MCP 2025-03-26)"
        })
        .to_string();
        write_http_response(&mut stream, 403, body.as_bytes(), &[], None).await;
        return;
    }

    let method_up = req.method.to_ascii_uppercase();

    let expected_token = rt.config.api_token.as_deref().unwrap_or("");
    if !is_bearer_authorized(&req.headers, expected_token) {
        let body = json!({ "error": "Thiếu hoặc sai Bearer token" }).to_string();
        write_http_response(
            &mut stream,
            401,
            body.as_bytes(),
            &[("WWW-Authenticate", "Bearer realm=\"ctdozlite-mcp\"")],
            cors.as_deref(),
        )
        .await;
        return;
    }

    if method_up == "OPTIONS" {
        let extra = [
            ("Access-Control-Allow-Methods", "GET, POST, DELETE, OPTIONS"),
            (
                "Access-Control-Allow-Headers",
                "Content-Type, Authorization, Mcp-Session-Id",
            ),
        ];
        write_http_response(&mut stream, 204, &[], &extra, cors.as_deref()).await;
        return;
    }

    let path_trimmed = req
        .target
        .split_once('?')
        .map(|(p, _)| p)
        .unwrap_or(&req.target)
        .trim_end_matches('/');
    let path = if path_trimmed.is_empty() {
        "/"
    } else {
        path_trimmed
    };

    if method_up == "DELETE" && matches!(path, "/mcp" | "/api/v1/mcp") {
        let Some(sid) = req
            .headers
            .get("mcp-session-id")
            .map(String::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            let body = json!({ "error": "Thiếu Mcp-Session-Id header" }).to_string();
            write_http_response(&mut stream, 400, body.as_bytes(), &[], cors.as_deref()).await;
            return;
        };
        if rt.terminate_mcp_session(sid) {
            write_http_response(&mut stream, 204, &[], &[], cors.as_deref()).await;
        } else {
            let body =
                json!({ "error": "Mcp-Session-Id không tồn tại hoặc đã kết thúc" }).to_string();
            write_http_response(&mut stream, 404, body.as_bytes(), &[], cors.as_deref()).await;
        }
        return;
    }

    if method_up == "GET" && matches!(path, "/mcp" | "/api/v1/mcp/events") {
        let Some(sid) = req
            .headers
            .get("mcp-session-id")
            .map(String::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            let body = json!({ "error": "Thiếu Mcp-Session-Id header" }).to_string();
            write_http_response(&mut stream, 400, body.as_bytes(), &[], cors.as_deref()).await;
            return;
        };
        let Some(closed_rx) = rt.subscribe_mcp_session_closed(sid) else {
            let body =
                json!({ "error": "Mcp-Session-Id không tồn tại hoặc đã kết thúc" }).to_string();
            write_http_response(&mut stream, 404, body.as_bytes(), &[], cors.as_deref()).await;
            return;
        };
        if let Err(e) = rt.check_app_unlocked() {
            let body = json!({ "error": e }).to_string();
            write_http_response(&mut stream, 423, body.as_bytes(), &[], cors.as_deref()).await;
            return;
        }
        let sid_owned = sid.to_string();
        stream_sse_events(stream, rt, sid_owned, closed_rx, cors).await;
        return;
    }

    if method_up == "POST" && matches!(path, "/mcp" | "/api/v1/mcp") {
        let legacy_api_route = path == "/api/v1/mcp" && !req.headers.contains_key("mcp-session-id");
        let parsed: Value = match serde_json::from_str(&req.body) {
            Ok(v) => v,
            Err(e) => {
                if legacy_api_route {
                    let (status, payload) =
                        handle_rest_request_with_runtime(&rt, &req.method, &req.target, &req.body)
                            .await;
                    let body_bytes = payload.to_string().into_bytes();
                    write_http_response(&mut stream, status, &body_bytes, &[], cors.as_deref())
                        .await;
                    return;
                }
                let err_payload = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("Parse error: {e}") }
                });
                let body_bytes = err_payload.to_string().into_bytes();
                write_http_response(&mut stream, 400, &body_bytes, &[], cors.as_deref()).await;
                return;
            }
        };
        if legacy_api_route && !mcp_request_contains_initialize(&parsed) {
            let (status, payload) =
                handle_rest_request_with_runtime(&rt, &req.method, &req.target, &req.body).await;
            let body_bytes = payload.to_string().into_bytes();
            write_http_response(&mut stream, status, &body_bytes, &[], cors.as_deref()).await;
            return;
        }

        let active_sid = match req.headers.get("mcp-session-id") {
            Some(raw_sid) => {
                let sid_trim = raw_sid.trim();
                if sid_trim.is_empty() {
                    let body =
                        json!({ "error": "Mcp-Session-Id header không được để trống" }).to_string();
                    write_http_response(&mut stream, 400, body.as_bytes(), &[], cors.as_deref())
                        .await;
                    return;
                }
                if !rt.is_mcp_session_active(sid_trim) {
                    let body = json!({ "error": "Mcp-Session-Id không tồn tại hoặc đã kết thúc" })
                        .to_string();
                    write_http_response(&mut stream, 404, body.as_bytes(), &[], cors.as_deref())
                        .await;
                    return;
                }
                Some(sid_trim.to_string())
            }
            None => {
                if !mcp_request_contains_initialize(&parsed) {
                    let body = json!({
                        "error": "Thiếu Mcp-Session-Id header cho yêu cầu không phải initialize"
                    })
                    .to_string();
                    write_http_response(&mut stream, 400, body.as_bytes(), &[], cors.as_deref())
                        .await;
                    return;
                }
                None
            }
        };

        let msg_opt = Box::pin(handle_mcp_message(&rt, &parsed)).await;
        let session_id_out = match active_sid {
            Some(existing) => Some(existing),
            None if mcp_response_has_success(&msg_opt) => match rt.create_mcp_session() {
                Ok(fresh) => Some(fresh),
                Err(e) => {
                    let body =
                        json!({ "error": format!("Không tạo được phiên MCP: {e}") }).to_string();
                    write_http_response(&mut stream, 500, body.as_bytes(), &[], cors.as_deref())
                        .await;
                    return;
                }
            },
            None => None,
        };

        match (msg_opt, session_id_out.as_deref()) {
            (None, Some(sid)) => {
                write_http_response(
                    &mut stream,
                    202,
                    &[],
                    &[("Mcp-Session-Id", sid)],
                    cors.as_deref(),
                )
                .await;
            }
            (None, None) => {
                write_http_response(&mut stream, 202, &[], &[], cors.as_deref()).await;
            }
            (Some(resp), Some(sid)) => {
                let status = if mcp_response_is_profile_denied(&resp) {
                    403
                } else {
                    200
                };
                let body_bytes = resp.to_string().into_bytes();
                write_http_response(
                    &mut stream,
                    status,
                    &body_bytes,
                    &[("Mcp-Session-Id", sid)],
                    cors.as_deref(),
                )
                .await;
            }
            (Some(resp), None) => {
                let status = if mcp_response_is_profile_denied(&resp) {
                    403
                } else {
                    400
                };
                let body_bytes = resp.to_string().into_bytes();
                write_http_response(&mut stream, status, &body_bytes, &[], cors.as_deref()).await;
            }
        }
        return;
    }

    let (status, payload) =
        handle_rest_request_with_runtime(&rt, &req.method, &req.target, &req.body).await;
    let body_bytes = payload.to_string().into_bytes();
    write_http_response(&mut stream, status, &body_bytes, &[], cors.as_deref()).await;
}

/// Validate `cfg.api_token` and bind the local HTTP REST + MCP TCP listener on `127.0.0.1:<port>`.
///
/// # Errors
/// Returns an error if `CTDOZLITE_API_TOKEN` is unset/empty or if binding the TCP socket fails.
pub async fn bind_local_http_listener(cfg: &McpConfig, port: u16) -> Result<TcpListener> {
    if !cfg
        .api_token
        .as_deref()
        .map(str::trim)
        .is_some_and(|t| !t.is_empty())
    {
        anyhow::bail!("Cần đặt CTDOZLITE_API_TOKEN để bật REST/MCP HTTP");
    }
    Ok(TcpListener::bind(("127.0.0.1", port)).await?)
}

/// Bind the local HTTP REST + Streamable HTTP (`/mcp`) + SSE server to `127.0.0.1:<port>`
/// and serve until runtime shutdown.
///
/// # Errors
/// Returns an error if `CTDOZLITE_API_TOKEN` is unset/empty or if binding the TCP socket fails.
pub async fn run_local_http_server_with_runtime(runtime: Arc<McpRuntime>, port: u16) -> Result<()> {
    let listener = bind_local_http_listener(&runtime.config, port).await?;
    serve_http_on_listener(runtime, listener).await
}

/// Serve HTTP REST + Streamable HTTP + SSE on an already-bound `TcpListener`.
///
/// # Errors
/// Returns an error if `api_token` is unset/empty or on fatal listener setup failures.
pub async fn serve_http_on_listener(runtime: Arc<McpRuntime>, listener: TcpListener) -> Result<()> {
    if !runtime
        .config
        .api_token
        .as_deref()
        .map(str::trim)
        .is_some_and(|t| !t.is_empty())
    {
        anyhow::bail!("Cần đặt CTDOZLITE_API_TOKEN để bật REST/MCP HTTP");
    }
    let mut shut = runtime.subscribe_shutdown();
    let mut accept_error_logged = false;

    loop {
        tokio::select! {
            _ = shut.changed() => {
                if *shut.borrow() {
                    break;
                }
            }
            accept_res = listener.accept() => {
                let (stream, _) = match accept_res {
                    Ok(conn) => {
                        accept_error_logged = false;
                        conn
                    }
                    Err(error) => {
                        if !accept_error_logged {
                            eprintln!(
                                "⚠️ Lỗi chấp nhận kết nối HTTP tạm thời, sẽ thử lại sau 100 ms: {error}"
                            );
                            accept_error_logged = true;
                        }
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                let rt = Arc::clone(&runtime);
                tokio::spawn(async move {
                    handle_http_stream(rt, stream).await;
                });
            }
        }
    }
    Ok(())
}
