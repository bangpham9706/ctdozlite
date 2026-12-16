//! Catalog and execution handlers for all `ctdozlite` MCP tools.
//!
//! This module owns the `tools/list` specification and the `tools/call`
//! dispatch for the chats, messages, contacts, search, files, attachments,
//! privacy and scheduled families. Guardrails (read-only mode, bound thread,
//! thread allow-list, upload/download sandboxes) come from
//! [`crate::api_mcp::config::McpConfig`]; history access goes through the
//! profile-owner checked path in this module.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::Mutex;

use crate::chat::{self, ChatMessage};
use crate::scheduler;
use crate::session::Session;
use crate::store::{self, MessageStore, StoredMessage};

use super::config::{is_group_thread_alias, normalize_thread_key, McpConfig};
use super::runtime::{call_tool_definitions, is_call_tool, McpRuntime};
use super::{load_autoreply_rules, save_autoreply_rules, AutoReplyRule};

const PROFILE_ACCESS_ERROR: &str = "Hồ sơ dữ liệu thuộc tài khoản khác hoặc chưa đăng nhập";

#[derive(Debug)]
struct ProfileAccessDenied;

impl std::fmt::Display for ProfileAccessDenied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(PROFILE_ACCESS_ERROR)
    }
}

impl std::error::Error for ProfileAccessDenied {}

/// Shared context handed to every tool handler.
pub struct ToolContext<'a> {
    pub config: &'a McpConfig,
    pub session: &'a Arc<Mutex<Session>>,
    pub db_path: &'a str,
}

/// Result returned by [`execute_tool`], supporting mixed MCP `text` and `image` blocks.
#[derive(Debug, Clone)]
pub struct ToolResult {
    pub is_error: bool,
    pub profile_access_denied: bool,
    pub http_status_override: Option<u16>,
    pub content: Vec<Value>,
    pub json_payload: Value,
}

impl ToolResult {
    pub fn ok_json(payload: Value) -> Self {
        let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string());
        Self {
            is_error: false,
            profile_access_denied: false,
            http_status_override: None,
            content: vec![json!({ "type": "text", "text": text })],
            json_payload: payload,
        }
    }

    pub fn ok_with_image(payload: Value, b64_data: String, mime_type: &str) -> Self {
        let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string());
        Self {
            is_error: false,
            profile_access_denied: false,
            http_status_override: None,
            content: vec![
                json!({ "type": "text", "text": text }),
                json!({
                    "type": "image",
                    "data": b64_data,
                    "mimeType": mime_type,
                }),
            ],
            json_payload: payload,
        }
    }

    pub fn err(msg: impl Into<String>) -> Self {
        let m = msg.into();
        let profile_denied = m == PROFILE_ACCESS_ERROR;
        let payload = json!({ "error": m });
        let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string());
        Self {
            is_error: true,
            profile_access_denied: profile_denied,
            http_status_override: if profile_denied { Some(403) } else { None },
            content: vec![json!({ "type": "text", "text": text })],
            json_payload: payload,
        }
    }

    pub fn profile_access_denied() -> Self {
        Self::err(PROFILE_ACCESS_ERROR)
    }

    pub fn operational_err(msg: impl Into<String>) -> Self {
        let payload = json!({ "ok": false, "error": msg.into() });
        let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string());
        Self {
            is_error: true,
            profile_access_denied: false,
            http_status_override: Some(500),
            content: vec![json!({ "type": "text", "text": text })],
            json_payload: payload,
        }
    }

    pub(crate) fn from_history_err(err: anyhow::Error, context: Option<&str>) -> Self {
        if err.is::<ProfileAccessDenied>() {
            Self::profile_access_denied()
        } else if let Some(prefix) = context {
            Self::err(format!("{prefix}: {err}"))
        } else {
            Self::err(err.to_string())
        }
    }
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn bool_arg(args: &Value, key: &str, default: bool) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn u64_arg(args: &Value, key: &str, default: u64) -> u64 {
    args.get(key).and_then(Value::as_u64).unwrap_or(default)
}

fn i64_arg(args: &Value, key: &str) -> Option<i64> {
    args.get(key).and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
    })
}

fn resolve_is_group_arg(args: &Value, key: &str, raw_tid: Option<&str>) -> bool {
    args.get(key)
        .and_then(Value::as_bool)
        .unwrap_or_else(|| raw_tid.is_some_and(is_group_thread_alias))
}

fn extract_resp_msg_id(resp: &Value) -> String {
    resp.get("data")
        .and_then(|d| d.get("msgId"))
        .and_then(|v| match v {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
        .unwrap_or_default()
}

async fn session_account(session: &Arc<Mutex<Session>>) -> String {
    session
        .lock()
        .await
        .login
        .as_ref()
        .map(|login| login.uin.clone())
        .unwrap_or_default()
}

#[derive(Clone, Copy)]
enum HistoryAccess {
    ReadMessages,
    ReadScheduled,
    WriteMessages,
    WriteScheduled,
}

fn check_configured_history_owner(conn: &Connection, uin: &str) -> Result<()> {
    let has_owner_table: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'profile_owner')",
        [],
        |row| row.get(0),
    )?;
    if has_owner_table {
        let owner: Option<String> = conn
            .query_row(
                "SELECT account_id FROM profile_owner WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        if owner
            .as_deref()
            .is_some_and(|owner| uin.is_empty() || owner != uin)
        {
            return Err(ProfileAccessDenied.into());
        }
    }
    Ok(())
}

async fn with_history<T: Send + 'static>(
    uin: String,
    configured_db: &str,
    access: HistoryAccess,
    operation: impl FnOnce(&mut MessageStore, &str) -> Result<T> + Send + 'static,
) -> Result<Option<T>> {
    if configured_db.is_empty() && uin.is_empty() {
        return Ok(None);
    }
    let configured_db = configured_db.to_owned();
    tokio::task::spawn_blocking(move || {
        let configured = !configured_db.is_empty();
        let path = if configured {
            configured_db
        } else {
            store::db_path_for_account(&uin)
        };
        let mut store = MessageStore::open_no_migrate_checked(&path, |conn| {
            if configured {
                let tx = conn.unchecked_transaction()?;
                check_configured_history_owner(&tx, &uin)?;
                tx.commit()?;
            }
            Ok(())
        })?;
        if matches!(
            access,
            HistoryAccess::ReadMessages | HistoryAccess::WriteMessages
        ) {
            store.ensure_schema()?;
        }
        store.conn.execute_batch(match access {
            HistoryAccess::WriteMessages | HistoryAccess::WriteScheduled => "BEGIN IMMEDIATE",
            HistoryAccess::ReadMessages | HistoryAccess::ReadScheduled => "BEGIN DEFERRED",
        })?;
        if configured {
            check_configured_history_owner(&store.conn, &uin)?;
        }
        if matches!(access, HistoryAccess::WriteScheduled) {
            scheduler::init_scheduler_schema(&store.conn)?;
        }
        let result = operation(&mut store, &uin)?;
        store.conn.execute_batch("COMMIT")?;
        Ok(Some(result))
    })
    .await?
}

fn load_account_threads(uin: &str, store: &MessageStore, max_msgs: usize) -> Vec<chat::Thread> {
    let mut threads = if !uin.is_empty() {
        chat::load_threads_cache_for(uin)
    } else {
        chat::load_threads_cache()
    };
    let _ = store.hydrate_threads(&mut threads, max_msgs);
    threads
}

fn stored_message_by_id(store: &MessageStore, msg_id: &str) -> Result<Option<StoredMessage>> {
    store
        .conn
        .query_row(
            "SELECT msg_id, thread_id, sender_id, sender_name, text, msg_type, ts, is_outgoing, raw_json
             FROM messages WHERE msg_id = ?1",
            rusqlite::params![msg_id],
            |row| {
                let is_outgoing_num: i64 = row.get(7)?;
                Ok(StoredMessage {
                    msg_id: row.get(0)?,
                    thread_id: row.get(1)?,
                    sender_id: row.get(2).unwrap_or_default(),
                    sender_name: row.get(3).unwrap_or_default(),
                    text: row.get(4).unwrap_or_default(),
                    msg_type: row.get(5).unwrap_or_default(),
                    ts: row.get(6)?,
                    is_outgoing: is_outgoing_num != 0,
                    raw_json: row.get(8).unwrap_or_default(),
                })
            },
        )
        .optional()
        .map_err(Into::into)
}

fn thread_is_group(store: &MessageStore, thread_id: &str) -> Result<Option<bool>> {
    store
        .conn
        .query_row(
            "SELECT is_group FROM threads WHERE thread_id = ?1",
            rusqlite::params![thread_id],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .map(|opt| opt.map(|n| n != 0))
        .map_err(Into::into)
}

fn delete_message_exact(store: &MessageStore, thread_id: &str, msg_id: &str) -> Result<usize> {
    Ok(store.conn.execute(
        "DELETE FROM messages WHERE thread_id = ?1 AND msg_id = ?2",
        rusqlite::params![thread_id, msg_id],
    )?)
}

fn stored_message_to_chat_message(sm: &StoredMessage) -> ChatMessage {
    let mt_low = sm.msg_type.trim().to_ascii_lowercase();
    let is_sticker_msg = mt_low.contains("sticker") || mt_low == "5" || sm.text == "[Nhãn dán]";

    let mut sticker_id = None;
    let mut sticker_cate_id = None;
    let mut sticker_type = None;
    let mut reply_to_id = None;
    let mut reply_to_sender = None;
    let mut reply_to_text = None;
    let mut reply_to_thumb = None;
    let mut link_url = None;
    let mut link_title = None;
    let mut link_desc = None;
    let mut link_thumb = None;
    let mut photo_original_url = None;
    let mut link_src = None;

    if !sm.raw_json.trim().is_empty() {
        if let Ok(val) = serde_json::from_str::<Value>(&sm.raw_json) {
            sticker_id = val.get("stickerId").and_then(Value::as_u64).or_else(|| {
                if is_sticker_msg {
                    val.get("id").and_then(Value::as_u64)
                } else {
                    None
                }
            });
            if sticker_id.is_some() || is_sticker_msg {
                sticker_cate_id = val
                    .get("cateId")
                    .or_else(|| val.get("catId"))
                    .and_then(Value::as_u64);
                sticker_type = val.get("type").and_then(Value::as_u64).map(|n| n as u32);
            }
            reply_to_id = val
                .get("reply_to_id")
                .and_then(Value::as_str)
                .map(str::to_string);
            reply_to_sender = val
                .get("reply_to_sender")
                .and_then(Value::as_str)
                .map(str::to_string);
            reply_to_text = val
                .get("reply_to_text")
                .and_then(Value::as_str)
                .map(str::to_string);
            reply_to_thumb = val
                .get("reply_to_thumb")
                .and_then(Value::as_str)
                .map(str::to_string);
            link_url = ["link_url", "href", "url", "fileUrl", "photo_original_url"]
                .iter()
                .find_map(|k| {
                    val.get(*k)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                });
            link_title = ["link_title", "fileName", "name", "title"]
                .iter()
                .find_map(|k| {
                    val.get(*k)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                });
            link_desc = ["link_desc", "description", "caption"]
                .iter()
                .find_map(|k| {
                    val.get(*k)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                });
            link_thumb = val
                .get("link_thumb")
                .or_else(|| val.get("thumb"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            photo_original_url = val
                .get("photo_original_url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            link_src = val
                .get("link_src")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
        }
    }

    let parsed_kind = crate::message_model::MessageKind::from_wire_name(&sm.msg_type);
    let kind = if sticker_id.is_some() || is_sticker_msg {
        crate::message_model::MessageKind::Sticker
    } else if parsed_kind != crate::message_model::MessageKind::Unknown {
        parsed_kind
    } else {
        crate::message_model::MessageKind::Text
    };

    ChatMessage {
        id: sm.msg_id.clone(),
        sender: if !sm.sender_name.is_empty() {
            sm.sender_name.clone()
        } else {
            sm.sender_id.clone()
        },
        text: sm.text.clone(),
        time: crate::clock::message_time(sm.ts),
        is_outgoing: sm.is_outgoing,
        ts: sm.ts,
        kind,
        sticker_id,
        sticker_cate_id,
        sticker_type,
        reply_to_id,
        reply_to_sender,
        reply_to_text,
        reply_to_thumb,
        link_url,
        link_title,
        link_desc,
        link_thumb,
        photo_original_url,
        link_src,
        ..Default::default()
    }
}

/// Normalized attachment or link metadata extracted from a persisted message.
#[derive(Debug, Clone, Serialize)]
pub struct AttachmentInfo {
    pub kind: String,
    pub file_name: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumb_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
}

fn extract_attachment_info(msg: &StoredMessage) -> Option<AttachmentInfo> {
    let mt_low = msg.msg_type.trim().to_ascii_lowercase();
    if mt_low.contains("sticker") || mt_low == "5" || msg.text == "[Nhãn dán]" {
        return None;
    }

    let mut url = String::new();
    let mut title: Option<String> = None;
    let mut thumb_url: Option<String> = None;
    let mut source: Option<String> = None;
    let mut caption: Option<String> = None;

    if !msg.raw_json.trim().is_empty() {
        if let Ok(val) = serde_json::from_str::<Value>(&msg.raw_json) {
            url = ["link_url", "href", "url", "fileUrl", "photo_original_url"]
                .iter()
                .find_map(|key| {
                    val.get(*key)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or_default()
                .to_string();
            title = val
                .get("link_title")
                .or_else(|| val.get("fileName"))
                .or_else(|| val.get("name"))
                .or_else(|| val.get("title"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            thumb_url = val
                .get("link_thumb")
                .or_else(|| val.get("thumb"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            source = val
                .get("link_src")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            caption = val
                .get("link_desc")
                .or_else(|| val.get("description"))
                .or_else(|| val.get("caption"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
        }
    }

    let is_image = matches!(mt_low.as_str(), "chat.photo" | "photo" | "image" | "2")
        || source.as_deref() == Some("Hình ảnh Zalo")
        || msg.text.starts_with("[Hình ảnh]")
        || (!url.is_empty() && chat::is_direct_image_url(&url));
    let is_video = matches!(mt_low.as_str(), "chat.video" | "video" | "4")
        || source.as_deref() == Some("Video Zalo")
        || msg.text.starts_with("[Video]");
    let is_voice = matches!(mt_low.as_str(), "chat.voice" | "voice" | "3")
        || source.as_deref() == Some("Thoại Zalo")
        || msg.text.starts_with("[Tin nhắn thoại]");
    let is_file = matches!(mt_low.as_str(), "chat.file" | "file" | "19" | "share.file")
        || source.as_deref() == Some("Tập tin Zalo")
        || msg.text.starts_with("[Tập tin]")
        || url.to_ascii_lowercase().contains("/renewmedia");

    let kind = if is_image && !is_file {
        "image"
    } else if is_video {
        "video"
    } else if is_voice {
        "voice"
    } else if is_file {
        "file"
    } else if !url.is_empty() {
        "link"
    } else {
        return None;
    };

    let file_name = chat::resolve_attachment_file_name(title.as_deref(), &msg.text, &url);
    Some(AttachmentInfo {
        kind: kind.to_string(),
        file_name,
        url,
        thumb_url,
        source,
        caption,
    })
}

fn list_attachments_on_store(
    store: &MessageStore,
    thread_id: Option<&str>,
    expected_is_group: Option<bool>,
    kind: Option<&str>,
    limit: usize,
    offset: usize,
    mut allow_thread: impl FnMut(&str, bool) -> bool,
) -> Result<Vec<Value>> {
    let mut type_map: HashMap<String, bool> = HashMap::new();
    {
        let mut stmt = store
            .conn
            .prepare("SELECT thread_id, is_group FROM threads")?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? != 0))
        })?;
        for row in rows {
            let (tid, is_group) = row?;
            type_map.insert(tid, is_group);
        }
    }

    let kind_filter = kind
        .map(|k| k.trim().to_ascii_lowercase())
        .filter(|k| !k.is_empty() && k != "all");
    let mut stmt = store.conn.prepare(
        "SELECT msg_id, thread_id, sender_id, sender_name, text, msg_type, ts, is_outgoing, raw_json
         FROM messages ORDER BY ts DESC",
    )?;
    let rows = stmt.query_map([], |row| {
        let is_outgoing_num: i64 = row.get(7)?;
        Ok(StoredMessage {
            msg_id: row.get(0)?,
            thread_id: row.get(1)?,
            sender_id: row.get(2).unwrap_or_default(),
            sender_name: row.get(3).unwrap_or_default(),
            text: row.get(4).unwrap_or_default(),
            msg_type: row.get(5).unwrap_or_default(),
            ts: row.get(6)?,
            is_outgoing: is_outgoing_num != 0,
            raw_json: row.get(8).unwrap_or_default(),
        })
    })?;

    let mut out = Vec::new();
    let mut skipped = 0usize;
    for row in rows {
        let msg = row?;
        let msg_is_group = type_map
            .get(&msg.thread_id)
            .copied()
            .unwrap_or_else(|| normalize_thread_key(&msg.thread_id) != msg.thread_id);
        if let Some(tid) = thread_id {
            if normalize_thread_key(&msg.thread_id) != normalize_thread_key(tid) {
                continue;
            }
        }
        if let Some(expected) = expected_is_group {
            if msg_is_group != expected {
                continue;
            }
        }
        if !allow_thread(&msg.thread_id, msg_is_group) {
            continue;
        }
        let Some(att) = extract_attachment_info(&msg) else {
            continue;
        };
        if let Some(ref expected_kind) = kind_filter {
            if &att.kind != expected_kind {
                continue;
            }
        }
        if skipped < offset {
            skipped += 1;
            continue;
        }
        out.push(json!({
            "msg_id": msg.msg_id,
            "thread_id": msg.thread_id,
            "sender_id": msg.sender_id,
            "sender_name": msg.sender_name,
            "ts": msg.ts,
            "is_outgoing": msg.is_outgoing,
            "text": msg.text,
            "attachment": att,
        }));
        if out.len() >= limit {
            break;
        }
    }
    Ok(out)
}

fn check_thread_bound(bound: &Option<String>, tool: &str, got: Option<&str>) -> Option<ToolResult> {
    match (bound, got) {
        (Some(want), Some(got)) if got != want => Some(ToolResult::err(format!(
            "wrong_thread: tool '{tool}' locked to thread '{want}'"
        ))),
        (Some(want), None) => Some(ToolResult::err(format!(
            "wrong_thread: tool '{tool}' requires thread '{want}'"
        ))),
        _ => None,
    }
}

async fn resolve_bound_thread_is_group(ctx: &ToolContext<'_>) -> Result<Option<bool>, String> {
    let Some(raw) = ctx.config.bound_thread.as_deref() else {
        return Ok(None);
    };
    if is_group_thread_alias(raw) {
        return Ok(Some(true));
    }
    let norm = normalize_thread_key(raw);
    let uin = session_account(ctx.session).await;
    let threads = if uin.is_empty() {
        chat::load_threads_cache()
    } else {
        chat::load_threads_cache_for(&uin)
    };
    let mut direct = false;
    let mut group = false;
    for t in &threads {
        if normalize_thread_key(&t.id) == norm {
            if t.is_group {
                group = true;
            } else {
                direct = true;
            }
        }
    }
    if direct && group {
        return Ok(None);
    }
    if group {
        return Ok(Some(true));
    }
    if direct {
        return Ok(Some(false));
    }
    if ctx.db_path.is_empty() {
        return Ok(None);
    }
    let db = ctx.db_path.to_string();
    let key = norm.clone();
    let group_alias = format!("group_{key}");
    let wire_key = chat::group_wire_id(&key);
    let res = with_history(uin, &db, HistoryAccess::ReadMessages, move |store, _| {
        let mut stmt = store.conn.prepare(
            "SELECT is_group FROM threads
             WHERE thread_id = ?1 OR thread_id = ?2 OR thread_id = ?3",
        )?;
        let rows = stmt.query_map(
            rusqlite::params![key, group_alias, wire_key],
            |r| r.get::<_, i64>(0),
        )?;
        let mut d = false;
        let mut g = false;
        for row in rows {
            if row? != 0 {
                g = true;
            } else {
                d = true;
            }
        }
        Ok((d, g))
    })
    .await;
    match res {
        Ok(Some((true, false))) => Ok(Some(false)),
        Ok(Some((false, true))) => Ok(Some(true)),
        _ => Ok(None),
    }
}

async fn check_bound_thread_typed(
    ctx: &ToolContext<'_>,
    tool: &str,
    got: Option<&str>,
    is_group: bool,
) -> Result<(), String> {
    if ctx.config.bound_thread.is_none() {
        return Ok(());
    }
    ctx.config.check_thread_bound(tool, got)?;
    let hint = resolve_bound_thread_is_group(ctx).await?;
    ctx.config
        .check_thread_bound_typed_with_hint(tool, got, is_group, hint)
}

/// Load a stored message together with its thread type (`is_group` from the threads table).
async fn load_stored_message_typed(
    ctx: &ToolContext<'_>,
    msg_id: &str,
) -> Result<Option<(StoredMessage, Option<bool>)>> {
    if ctx.db_path.is_empty() {
        return Ok(None);
    }
    let mid = msg_id.to_string();
    let res = with_history(
        session_account(ctx.session).await,
        ctx.db_path,
        HistoryAccess::ReadMessages,
        move |store, _| {
            let sm = stored_message_by_id(store, &mid)?;
            Ok(match sm {
                Some(sm) => {
                    let is_group = thread_is_group(store, &sm.thread_id)?;
                    Some((sm, is_group))
                }
                None => None,
            })
        },
    )
    .await?;
    Ok(res.flatten())
}

/// Verify a stored source message against the allow-list, the typed bound scope, and the
/// caller-supplied thread identity (normalized key plus direct/group agreement).
fn check_source_message_belonging(
    config: &McpConfig,
    tool: &str,
    sm: &StoredMessage,
    sm_is_group: Option<bool>,
    supplied_tid: Option<&str>,
    supplied_is_group: Option<bool>,
    hint: Option<bool>,
) -> Result<(), String> {
    let resolved_is_group = sm_is_group.unwrap_or_else(|| is_group_thread_alias(&sm.thread_id));
    config.check_thread_allowed(&sm.thread_id)?;
    config.check_thread_bound_typed_with_hint(
        tool,
        Some(&sm.thread_id),
        resolved_is_group,
        hint,
    )?;
    if let Some(tid) = supplied_tid {
        let type_agrees = supplied_is_group.is_none_or(|g| g == resolved_is_group);
        if normalize_thread_key(&sm.thread_id) == normalize_thread_key(tid) && type_agrees {
            return Ok(());
        }
        return Err(format!("Tin nhắn không thuộc hội thoại '{tid}'"));
    }
    Ok(())
}

/// Encode a QR payload as a PNG image and return `(base64_png, side_px)`.
fn encode_qr_png_b64(payload: &str) -> Result<(String, u32)> {
    use base64::Engine as _;
    use image::ImageEncoder as _;
    let code = qrcode::QrCode::new(payload.as_bytes())?;
    let mods = code.width();
    let quiet = 4usize;
    let scale = 6usize;
    let side = (mods + quiet * 2) * scale;
    let mut luma = vec![255u8; side * side];
    for y in 0..mods {
        for x in 0..mods {
            if code[(x, y)] == qrcode::Color::Dark {
                let py0 = (y + quiet) * scale;
                let px0 = (x + quiet) * scale;
                for dy in 0..scale {
                    let row = (py0 + dy) * side;
                    for dx in 0..scale {
                        luma[row + px0 + dx] = 0;
                    }
                }
            }
        }
    }
    let mut png_bytes = Vec::new();
    let encoder = image::codecs::png::PngEncoder::new(&mut png_bytes);
    encoder.write_image(
        &luma,
        side as u32,
        side as u32,
        image::ExtendedColorType::L8,
    )?;
    Ok((
        base64::engine::general_purpose::STANDARD.encode(png_bytes),
        side as u32,
    ))
}

async fn persist_outgoing_message(
    ctx: &ToolContext<'_>,
    thread_id: &str,
    is_group: bool,
    msg_id: String,
    text: String,
    msg_type: &str,
    raw_json: String,
) {
    if ctx.db_path.is_empty() {
        return;
    }
    let uin = session_account(ctx.session).await;
    let now_ms = crate::login::unix_now() * 1000;
    let final_id = if msg_id.is_empty() {
        format!("out_{now_ms}")
    } else {
        msg_id
    };
    let tid = thread_id.to_string();
    let mtype = msg_type.to_string();
    let _ = with_history(
        uin,
        ctx.db_path,
        HistoryAccess::WriteMessages,
        move |store, _| {
            let _ = store.upsert_thread(&store::StoredThread {
                thread_id: tid.clone(),
                name: tid.clone(),
                is_group,
                last_ts: now_ms,
                ..Default::default()
            });
            let _ = store.upsert_message(&StoredMessage {
                msg_id: final_id,
                thread_id: tid,
                sender_id: "0".into(),
                sender_name: "Tôi".into(),
                text,
                msg_type: mtype,
                ts: now_ms,
                is_outgoing: true,
                raw_json,
            });
            Ok(())
        },
    )
    .await;
}

fn tool_def(name: &str, description: &str, input_schema: Value) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": input_schema,
    })
}

/// Return the full MCP `tools/list` specification array.
///
/// The first eight entries are the legacy tools and stay byte-compatible with
/// the pre-split server; the next entries are the ported catalog plus the
/// session/account/event tools (39 advertised in total), and the runtime-owned
/// call family is appended last.
pub fn list_tool_definitions() -> Vec<Value> {
    let mut defs = vec![
        tool_def(
            "zalo_status",
            "Kiểm tra trạng thái phiên đăng nhập ctdozlite và thống kê dữ liệu cục bộ",
            json!({
                "type": "object",
                "properties": {}
            }),
        ),
        tool_def(
            "zalo_list_threads",
            "Liệt kê danh sách hội thoại (cá nhân, nhóm, Cloud của tôi)",
            json!({
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "description": "Số hội thoại tối đa (mặc định 50)" }
                }
            }),
        ),
        tool_def(
            "zalo_get_messages",
            "Đọc lịch sử tin nhắn của một hội thoại từ cơ sở dữ liệu cục bộ",
            json!({
                "type": "object",
                "properties": {
                    "thread_id": { "type": "string", "description": "ID hội thoại hoặc nhóm" },
                    "limit": { "type": "integer", "description": "Số tin nhắn gần nhất (mặc định 50)" }
                },
                "required": ["thread_id"]
            }),
        ),
        tool_def(
            "zalo_search_messages",
            "Tìm kiếm tin nhắn theo từ khóa trên toàn bộ lịch sử lưu trữ",
            json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Từ khóa cần tìm" },
                    "limit": { "type": "integer", "description": "Số kết quả tối đa (mặc định 50)" }
                },
                "required": ["query"]
            }),
        ),
        tool_def(
            "zalo_send_message",
            "Gửi tin nhắn văn bản tới người dùng hoặc nhóm Zalo",
            json!({
                "type": "object",
                "properties": {
                    "to_id": { "type": "string", "description": "ID người nhận hoặc nhóm" },
                    "text": { "type": "string", "description": "Nội dung tin nhắn" },
                    "is_group": { "type": "boolean", "description": "true nếu gửi vào nhóm" }
                },
                "required": ["to_id", "text"]
            }),
        ),
        tool_def(
            "zalo_schedule_message",
            "Hẹn giờ gửi tin nhắn vào một thời điểm trong tương lai",
            json!({
                "type": "object",
                "properties": {
                    "to_id": { "type": "string", "description": "ID người nhận hoặc nhóm" },
                    "thread_name": { "type": "string", "description": "Tên hiển thị của hội thoại" },
                    "text": { "type": "string", "description": "Nội dung tin nhắn" },
                    "when": { "type": "string", "description": "Thời점 phát tin: +15m, +2h, HH:MM, hoặc YYYY-MM-DD HH:MM" },
                    "is_group": { "type": "boolean", "description": "true nếu gửi vào nhóm" }
                },
                "required": ["to_id", "text", "when"]
            }),
        ),
        tool_def(
            "zalo_privacy",
            "Xem hoặc bật/tắt quyền LLM đọc ảnh/file của 1 thread (mặc định TẮT)",
            json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "description": "'status', 'on', hoặc 'off'" },
                    "thread_id": { "type": "string", "description": "ID hội thoại" }
                },
                "required": ["action", "thread_id"]
            }),
        ),
        tool_def(
            "zalo_configure_autoreply",
            "Xem hoặc thêm quy tắc tự động trả lời tin nhắn theo từ khóa",
            json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "description": "'list', 'add', hoặc 'clear'" },
                    "keyword": { "type": "string", "description": "Từ khóa kích hoạt (khi action='add')" },
                    "reply_text": { "type": "string", "description": "Nội dung tự động trả lời (khi action='add')" },
                    "match_mode": { "type": "string", "description": "'contains', 'exact', hoặc 'prefix'" }
                },
                "required": ["action"]
            }),
        ),
        tool_def(
            "zalo_list_friends",
            "Liệt kê danh sách bạn bè Zalo (có thể lọc theo tên và làm mới từ máy chủ)",
            json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Từ khóa lọc tên hoặc ID (không dấu)" },
                    "limit": { "type": "integer", "description": "Số lượng tối đa (mặc định 100)" },
                    "refresh": { "type": "boolean", "description": "true để tải mới từ máy chủ (mặc định true)" }
                }
            }),
        ),
        tool_def(
            "zalo_list_groups",
            "Liệt kê các nhóm chat Zalo đang tham gia",
            json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Từ khóa lọc tên nhóm (không dấu)" },
                    "limit": { "type": "integer", "description": "Số nhóm tối đa (mặc định 100)" },
                    "refresh": { "type": "boolean", "description": "true để tải mới từ máy chủ (mặc định true)" }
                }
            }),
        ),
        tool_def(
            "zalo_get_group_info",
            "Lấy thông tin chi tiết của một nhóm chat (tên, trưởng nhóm, phó nhóm, số thành viên, danh sách UID)",
            json!({
                "type": "object",
                "properties": {
                    "group_id": { "type": "string", "description": "ID nhóm Zalo" }
                },
                "required": ["group_id"]
            }),
        ),
        tool_def(
            "zalo_find_user_by_phone",
            "Tìm tài khoản Zalo theo số điện thoại",
            json!({
                "type": "object",
                "properties": {
                    "phone": { "type": "string", "description": "Số điện thoại (ví dụ 0912345678 hoặc 84912345678)" }
                },
                "required": ["phone"]
            }),
        ),
        tool_def(
            "zalo_get_user_status",
            "Kiểm tra trạng thái kết bạn và hoạt động trực tuyến gần đây của một người dùng",
            json!({
                "type": "object",
                "properties": {
                    "user_id": { "type": "string", "description": "ID người dùng Zalo" }
                },
                "required": ["user_id"]
            }),
        ),
        tool_def(
            "zalo_manage_friend",
            "Gửi, chấp nhận, từ chối hoặc hủy lời mời kết bạn",
            json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["send_request", "accept", "reject", "undo"], "description": "Hành động kết bạn" },
                    "user_id": { "type": "string", "description": "ID người dùng mục tiêu" },
                    "message": { "type": "string", "description": "Lời chào khi gửi lời mời kết bạn" }
                },
                "required": ["action", "user_id"]
            }),
        ),
        tool_def(
            "zalo_sync_messages",
            "Đồng bộ tin nhắn mới nhất từ máy chủ Zalo (hoặc lịch sử sâu hơn cho một hội thoại cụ thể) vào cơ sở dữ liệu cục bộ",
            json!({
                "type": "object",
                "properties": {
                    "thread_id": { "type": "string", "description": "Tùy chọn: chỉ đồng bộ sâu cho một hội thoại" },
                    "is_group": { "type": "boolean", "description": "true nếu thread_id là nhóm" }
                }
            }),
        ),
        tool_def(
            "zalo_manage_thread",
            "Ghim, tắt thông báo, ẩn, đánh dấu chưa đọc/đã xem, gửi trạng thái đang nhập hoặc xóa lịch sử hội thoại",
            json!({
                "type": "object",
                "properties": {
                    "thread_id": { "type": "string", "description": "ID hội thoại hoặc nhóm" },
                    "is_group": { "type": "boolean", "description": "true nếu là nhóm" },
                    "action": {
                        "type": "string",
                        "enum": ["pin", "unpin", "mute", "unmute", "hide", "unhide", "unread", "read", "seen", "typing", "delete"],
                        "description": "Thao tác trên hội thoại"
                    },
                    "duration_sec": { "type": "integer", "description": "Thời lượng tắt thông báo tính bằng giây khi action='mute' (-1 nếu vô thời hạn)" },
                    "last_msg_id": { "type": "string", "description": "ID tin nhắn cuối khi action='seen' hoặc 'delete'" }
                },
                "required": ["thread_id", "action"]
            }),
        ),
        tool_def(
            "zalo_forward_message",
            "Chuyển tiếp một tin nhắn hoặc nhãn dán đã lưu sang hội thoại khác",
            json!({
                "type": "object",
                "properties": {
                    "msg_id": { "type": "string", "description": "ID tin nhắn gốc trong lịch sử" },
                    "target_id": { "type": "string", "description": "ID hội thoại đích" },
                    "target_is_group": { "type": "boolean", "description": "true nếu đích là nhóm" }
                },
                "required": ["msg_id", "target_id"]
            }),
        ),
        tool_def(
            "zalo_react_message",
            "Thả cảm xúc (👍, ❤️, 😆, 😮, 😢, 😠) vào một tin nhắn",
            json!({
                "type": "object",
                "properties": {
                    "thread_id": { "type": "string", "description": "ID hội thoại" },
                    "msg_id": { "type": "string", "description": "ID tin nhắn" },
                    "reaction": { "type": "string", "description": "Biểu tượng cảm xúc (👍, ❤️, 😆, 😮, 😢, 😠) hoặc mã Zalo" },
                    "is_group": { "type": "boolean", "description": "true nếu là nhóm" }
                },
                "required": ["thread_id", "msg_id", "reaction"]
            }),
        ),
        tool_def(
            "zalo_recall_message",
            "Thu hồi một tin nhắn đã gửi cho tất cả mọi người",
            json!({
                "type": "object",
                "properties": {
                    "thread_id": { "type": "string", "description": "ID hội thoại" },
                    "msg_id": { "type": "string", "description": "ID tin nhắn cần thu hồi" },
                    "is_group": { "type": "boolean", "description": "true nếu là nhóm" }
                },
                "required": ["thread_id", "msg_id"]
            }),
        ),
        tool_def(
            "zalo_delete_message",
            "Xóa tin nhắn ở phía tôi (trên máy chủ Zalo và/hoặc cơ sở dữ liệu cục bộ)",
            json!({
                "type": "object",
                "properties": {
                    "thread_id": { "type": "string", "description": "ID hội thoại" },
                    "msg_id": { "type": "string", "description": "ID tin nhắn cần xóa" },
                    "is_group": { "type": "boolean", "description": "true nếu là nhóm" },
                    "local_only": { "type": "boolean", "description": "true nếu chỉ xóa trong SQLite cục bộ" }
                },
                "required": ["thread_id", "msg_id"]
            }),
        ),
        tool_def(
            "zalo_search_stickers",
            "Tìm kiếm nhãn dán (sticker) Zalo theo từ khóa tiếng Việt, tiếng Anh hoặc emoji",
            json!({
                "type": "object",
                "properties": {
                    "keyword": { "type": "string", "description": "Từ khóa tìm kiếm sticker" },
                    "limit": { "type": "integer", "description": "Số kết quả tối đa (mặc định 12)" }
                },
                "required": ["keyword"]
            }),
        ),
        tool_def(
            "zalo_send_sticker",
            "Gửi một nhãn dán (sticker) tới người dùng hoặc nhóm Zalo",
            json!({
                "type": "object",
                "properties": {
                    "to_id": { "type": "string", "description": "ID người nhận hoặc nhóm" },
                    "sticker_id": { "type": "integer", "description": "ID sticker" },
                    "cate_id": { "type": "integer", "description": "ID bộ sticker (cateId)" },
                    "sticker_type": { "type": "integer", "description": "Loại sticker (mặc định 7)" },
                    "is_group": { "type": "boolean", "description": "true nếu gửi vào nhóm" }
                },
                "required": ["to_id", "sticker_id", "cate_id"]
            }),
        ),
        tool_def(
            "zalo_send_file",
            "Gửi hình ảnh, video hoặc tập tin đính kèm tới người dùng/nhóm Zalo từ đường dẫn tệp cục bộ hoặc dữ liệu base64",
            json!({
                "type": "object",
                "properties": {
                    "to_id": { "type": "string", "description": "ID người nhận hoặc nhóm" },
                    "is_group": { "type": "boolean", "description": "true nếu gửi vào nhóm" },
                    "file_path": { "type": "string", "description": "Đường dẫn tệp trên máy cục bộ" },
                    "content_base64": { "type": "string", "description": "Nội dung tệp dạng base64 (dùng khi không truyền file_path)" },
                    "file_name": { "type": "string", "description": "Tên tệp khi dùng content_base64 (ví dụ bao_cao.pdf)" },
                    "caption": { "type": "string", "description": "Chú thích gửi kèm (tùy chọn)" }
                },
                "required": ["to_id"]
            }),
        ),
        tool_def(
            "zalo_list_attachments",
            "Liệt kê hình ảnh, tập tin, video, tin nhắn thoại và liên kết đã nhận/gửi trong lịch sử lưu trữ",
            json!({
                "type": "object",
                "properties": {
                    "thread_id": { "type": "string", "description": "Lọc theo hội thoại (tùy chọn)" },
                    "is_group": { "type": "boolean", "description": "Lọc theo loại hội thoại (true = nhóm, false = cá nhân)" },
                    "kind": { "type": "string", "enum": ["all", "image", "file", "video", "voice", "link"], "description": "Loại đính kèm" },
                    "limit": { "type": "integer", "description": "Số kết quả tối đa (mặc định 50)" },
                    "offset": { "type": "integer", "description": "Vị trí bắt đầu phân trang (mặc định 0)" }
                }
            }),
        ),
        tool_def(
            "zalo_download_file",
            "Tải tập tin hoặc hình ảnh đính kèm về thư mục an toàn (giữ nguyên tên tệp gốc) và tùy chọn trả về khối ảnh MCP cho AI vision",
            json!({
                "type": "object",
                "properties": {
                    "msg_id": { "type": "string", "description": "ID tin nhắn chứa tập tin/ảnh trong lịch sử" },
                    "url": { "type": "string", "description": "URL trực tiếp (khi không dùng msg_id)" },
                    "file_name": { "type": "string", "description": "Tên tệp gợi ý khi lưu" },
                    "return_image": { "type": "boolean", "description": "true để đính kèm khối MCP image nếu tệp là ảnh (<= 4 MiB)" },
                    "include_base64": { "type": "boolean", "description": "true để kèm chuỗi base64 trong JSON (<= 4 MiB)" }
                }
            }),
        ),
        tool_def(
            "zalo_manage_scheduled",
            "Xem danh sách hoặc hủy tin nhắn đang chờ gửi theo lịch hẹn",
            json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "cancel"], "description": "'list' hoặc 'cancel'" },
                    "thread_id": { "type": "string", "description": "Lọc theo hội thoại khi action='list'" },
                    "is_group": { "type": "boolean", "description": "Lọc theo loại hội thoại khi action='list'" },
                    "id": { "type": "integer", "description": "ID lịch hẹn cần hủy khi action='cancel'" }
                },
                "required": ["action"]
            }),
        ),
        tool_def(
            "zalo_validate_session",
            "Xác thực phiên Zalo hiện tại trực tiếp với máy chủ (Valid / Expired / Unreachable)",
            json!({ "type": "object", "properties": {} }),
        ),
        tool_def(
            "zalo_login_qr_start",
            "Tạo mã QR đăng nhập Zalo mới và trả về ảnh PNG (MCP image block) để quét trên điện thoại",
            json!({
                "type": "object",
                "properties": {
                    "language": { "type": "string", "description": "Ngôn ngữ QR (mặc định 'vi')" }
                }
            }),
        ),
        tool_def(
            "zalo_login_qr_complete",
            "Chờ quét và xác nhận mã QR đã tạo từ zalo_login_qr_start để hoàn tất đăng nhập và lưu session.json",
            json!({ "type": "object", "properties": {} }),
        ),
        tool_def(
            "zalo_accounts",
            "Liệt kê các tài khoản đã lưu hoặc chuyển đổi tài khoản đang hoạt động",
            json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "switch"], "description": "'list' hoặc 'switch' (mặc định 'list')" },
                    "target_uin": { "type": "string", "description": "UIN tài khoản đích khi action='switch'" }
                }
            }),
        ),
        tool_def(
            "zalo_get_events",
            "Đọc các sự kiện thời gian thực (tin nhắn đến/đi, tệp, lịch hẹn, thay đổi trạng thái) kể từ con trỏ cursor",
            json!({
                "type": "object",
                "properties": {
                    "since_cursor": { "type": "integer", "description": "Chỉ lấy sự kiện có cursor > since_cursor (mặc định 0)" },
                    "kinds": { "type": "array", "items": { "type": "string" }, "description": "Lọc theo loại sự kiện (ví dụ ['message_received', 'message_sent'])" },
                    "thread_id": { "type": "string", "description": "Lọc theo hội thoại" },
                    "is_group": { "type": "boolean", "description": "Lọc theo loại hội thoại (true = nhóm, false = cá nhân)" },
                    "limit": { "type": "integer", "description": "Số sự kiện tối đa (mặc định 50)" }
                }
            }),
        ),
        tool_def(
            "zalo_wait_for_events",
            "Long-poll chờ tới khi có sự kiện mới (tin nhắn đến, tệp, lịch hẹn, ...) hoặc hết timeout_ms",
            json!({
                "type": "object",
                "properties": {
                    "since_cursor": { "type": "integer", "description": "Con trỏ sự kiện đã xử lý trước đó" },
                    "kinds": { "type": "array", "items": { "type": "string" }, "description": "Lọc theo loại sự kiện" },
                    "thread_id": { "type": "string", "description": "Lọc theo hội thoại" },
                    "is_group": { "type": "boolean", "description": "Lọc theo loại hội thoại (true = nhóm, false = cá nhân)" },
                    "limit": { "type": "integer", "description": "Số sự kiện tối đa (mặc định 20)" },
                    "timeout_ms": { "type": "integer", "description": "Thời gian chờ tối đa tính bằng ms (mặc định 15000, tối đa 30000)" }
                }
            }),
        ),
    ];
    defs.extend(call_tool_definitions());
    defs
}

/// Execute an MCP tool call against the configured server context.
///
/// Canonical dispatch signature (transport seam): `execute_tool(runtime, name, args)`.
/// The tools slice originally assumed `execute_tool(config, session, db_path, name, args)`;
/// the integration maps that onto the runtime fields (`runtime.config`, `runtime.session`,
/// and `runtime.db_path`) to build the internal [`ToolContext`], and dispatches the call-tool
/// family through the injected runtime bridge before the generic match below.
///
/// App Lock is enforced here, at the single dispatch entry shared by MCP
/// `tools/call` and the REST tool routes, before any handler (including the
/// call-tool family) runs.
pub async fn execute_tool(runtime: &Arc<McpRuntime>, name: &str, args: &Value) -> ToolResult {
    if let Err(e) = runtime.check_app_unlocked() {
        return ToolResult::err(e);
    }
    if is_call_tool(name) {
        return match runtime.execute_call_tool(name, args).await {
            Some((status, payload)) if status < 400 => ToolResult::ok_json(payload),
            Some((status, payload)) => {
                let text =
                    serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string());
                ToolResult {
                    is_error: true,
                    profile_access_denied: false,
                    http_status_override: Some(status),
                    content: vec![json!({ "type": "text", "text": text })],
                    json_payload: payload,
                }
            }
            None => ToolResult::err(format!("Unknown tool: {name}")),
        };
    }
    let ctx = ToolContext {
        config: &runtime.config,
        session: &runtime.session,
        db_path: &runtime.db_path,
    };
    match name {
        "zalo_status" => exec_status(&ctx).await,
        "zalo_list_threads" => exec_list_threads(&ctx, args).await,
        "zalo_get_messages" => exec_get_messages(&ctx, args).await,
        "zalo_search_messages" => exec_search_messages(&ctx, args).await,
        "zalo_send_message" => exec_send_message(&ctx, args).await,
        "zalo_schedule_message" => exec_schedule_message(&ctx, args).await,
        "zalo_privacy" => exec_privacy(&ctx, args).await,
        "zalo_configure_autoreply" => exec_configure_autoreply(&ctx, args).await,
        "zalo_list_friends"
        | "zalo_list_groups"
        | "zalo_get_group_info"
        | "zalo_find_user_by_phone"
        | "zalo_get_user_status"
        | "zalo_manage_friend" => exec_contact_tool(&ctx, name, args).await,
        "zalo_sync_messages" | "zalo_manage_thread" => exec_thread_tool(&ctx, name, args).await,
        "zalo_forward_message"
        | "zalo_react_message"
        | "zalo_recall_message"
        | "zalo_delete_message"
        | "zalo_search_stickers"
        | "zalo_send_sticker" => exec_message_tool(&ctx, name, args).await,
        "zalo_send_file" | "zalo_list_attachments" | "zalo_download_file" => {
            exec_file_tool(&ctx, name, args).await
        }
        "zalo_manage_scheduled" => exec_automation_tool(&ctx, name, args).await,
        "zalo_validate_session" => exec_validate_session(runtime).await,
        "zalo_login_qr_start" => exec_login_qr_start(runtime, args).await,
        "zalo_login_qr_complete" => exec_login_qr_complete(runtime).await,
        "zalo_accounts" => exec_accounts(runtime, args).await,
        "zalo_get_events" => exec_events_tool(runtime, args, false).await,
        "zalo_wait_for_events" => exec_events_tool(runtime, args, true).await,
        _ => ToolResult::err(format!("Unknown tool: {name}")),
    }
}

async fn exec_status(ctx: &ToolContext<'_>) -> ToolResult {
    let (logged_in, uin, display_name) = {
        let s = ctx.session.lock().await;
        let logged_in = s.login.is_some() && s.zpw_sek.is_some();
        let uin = s.login.as_ref().map(|l| l.uin.clone()).unwrap_or_default();
        let display_name = s
            .login
            .as_ref()
            .map(|l| l.display_name.clone())
            .unwrap_or_default();
        (logged_in, uin, display_name)
    };
    let bound_hint = match resolve_bound_thread_is_group(ctx).await {
        Ok(h) => h,
        Err(e) => return ToolResult::err(e),
    };
    let cfg = ctx.config.clone();
    let counts = with_history(
        uin.clone(),
        ctx.db_path,
        HistoryAccess::ReadMessages,
        move |store, _| {
            let threads = store.all_threads().map_or(0, |v| {
                v.into_iter()
                    .filter(|t| cfg.is_thread_allowed_typed(&t.thread_id, t.is_group, bound_hint))
                    .count()
            });
            let scheduled =
                scheduler::list_pending_scheduled_on(&store.conn, None).map_or(0, |v| {
                    v.into_iter()
                        .filter(|item| {
                            cfg.is_thread_allowed_typed(&item.thread_id, item.is_group, bound_hint)
                        })
                        .count()
                });
            Ok((threads, scheduled))
        },
    )
    .await;
    let (thread_count, scheduled_count) = match counts {
        Err(error) if error.is::<ProfileAccessDenied>() => {
            return ToolResult::profile_access_denied()
        }
        Err(_) => (0, 0),
        Ok(v) => v.unwrap_or_default(),
    };
    ToolResult::ok_json(json!({
        "ok": true,
        "app": "ctdozlite",
        "version": env!("CARGO_PKG_VERSION"),
        "logged_in": logged_in,
        "uin": uin,
        "display_name": display_name,
        "threads_in_db": thread_count,
        "pending_scheduled": scheduled_count,
    }))
}

async fn exec_list_threads(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(50)
        .min(500) as usize;
    let result = with_history(
        session_account(ctx.session).await,
        ctx.db_path,
        HistoryAccess::ReadMessages,
        |store, uin| Ok(load_account_threads(uin, store, 5)),
    )
    .await;
    let threads = match result {
        Err(error) if error.is::<ProfileAccessDenied>() => {
            return ToolResult::profile_access_denied()
        }
        Err(_) => Vec::new(),
        Ok(v) => v.unwrap_or_default(),
    };
    let bound_hint = match resolve_bound_thread_is_group(ctx).await {
        Ok(h) => h,
        Err(e) => return ToolResult::err(e),
    };
    let items: Vec<Value> = threads
        .into_iter()
        .filter(|t| {
            ctx.config
                .is_thread_allowed_typed(&t.id, t.is_group, bound_hint)
        })
        .take(limit)
        .map(|t| {
            json!({
                "id": t.id,
                "name": t.name,
                "is_group": t.is_group,
                "preview": t.preview,
                "time": t.time,
                "message_count": t.messages.len(),
            })
        })
        .collect();
    ToolResult::ok_json(json!({ "threads": items }))
}

async fn exec_get_messages(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    if let Some(reject) = check_thread_bound(
        &ctx.config.bound_thread,
        "zalo_get_messages",
        args.get("thread_id").and_then(Value::as_str),
    ) {
        return reject;
    }
    let Some(tid) = args.get("thread_id").and_then(Value::as_str) else {
        return ToolResult::err("Missing required argument: thread_id");
    };
    if let Err(e) = ctx.config.check_thread_allowed(tid) {
        return ToolResult::err(e);
    }
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(50)
        .min(500) as usize;
    let thread_id = tid.to_owned();
    match with_history(
        session_account(ctx.session).await,
        ctx.db_path,
        HistoryAccess::ReadMessages,
        move |store, _| store.messages_for(&thread_id, limit),
    )
    .await
    {
        Ok(msgs) => ToolResult::ok_json(json!({
            "thread_id": tid,
            "messages": msgs.unwrap_or_default(),
        })),
        Err(error) => ToolResult::from_history_err(error, None),
    }
}

async fn exec_search_messages(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    if ctx.config.bound_thread.is_some() {
        return ToolResult::err(
            "wrong_thread: global search disabled in bound mode (run unbound --mcp)",
        );
    }
    let Some(q) = args.get("query").and_then(Value::as_str) else {
        return ToolResult::err("Missing required argument: query");
    };
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(50)
        .min(200) as usize;
    let query = q.to_owned();
    let cfg = ctx.config.clone();
    match with_history(
        session_account(ctx.session).await,
        ctx.db_path,
        HistoryAccess::ReadMessages,
        move |store, _| {
            let hits = store.search_messages(&query, limit)?;
            Ok(hits
                .into_iter()
                .filter(|hit| {
                    let hit_is_group = thread_is_group(store, &hit.thread_id)
                        .ok()
                        .flatten()
                        .unwrap_or_else(|| is_group_thread_alias(&hit.thread_id));
                    cfg.is_thread_allowed_typed(&hit.thread_id, hit_is_group, None)
                })
                .collect::<Vec<StoredMessage>>())
        },
    )
    .await
    {
        Ok(hits) => ToolResult::ok_json(json!({
            "query": q,
            "results": hits.unwrap_or_default(),
        })),
        Err(error) => ToolResult::from_history_err(error, None),
    }
}

async fn exec_send_message(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    if let Err(e) = ctx.config.check_write_allowed("zalo_send_message") {
        return ToolResult::err(e);
    }
    let raw_to = str_arg(args, "to_id");
    let is_group = resolve_is_group_arg(args, "is_group", raw_to);
    if let Err(e) = check_bound_thread_typed(ctx, "zalo_send_message", raw_to, is_group).await {
        return ToolResult::err(e);
    }
    let Some(to_id) = raw_to else {
        return ToolResult::err("Missing required argument: to_id");
    };
    let Some(text) = args.get("text").and_then(Value::as_str) else {
        return ToolResult::err("Missing required argument: text");
    };
    if let Err(e) = ctx.config.check_thread_allowed(to_id) {
        return ToolResult::err(e);
    }
    let s = ctx.session.lock().await.clone();
    let res = if is_group {
        chat::send_group_message(&s, to_id, text).await
    } else {
        chat::send_message(&s, to_id, text).await
    };
    match res {
        Ok(resp) => ToolResult::ok_json(json!({
            "ok": true,
            "to_id": to_id,
            "response": resp,
        })),
        Err(e) => ToolResult::err(e.to_string()),
    }
}

async fn exec_schedule_message(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    if let Err(e) = ctx.config.check_write_allowed("zalo_schedule_message") {
        return ToolResult::err(e);
    }
    let raw_to = str_arg(args, "to_id");
    let is_group = resolve_is_group_arg(args, "is_group", raw_to);
    if let Err(e) = check_bound_thread_typed(ctx, "zalo_schedule_message", raw_to, is_group).await
    {
        return ToolResult::err(e);
    }
    let Some(to_id) = raw_to else {
        return ToolResult::err("Missing required argument: to_id");
    };
    let Some(text) = args.get("text").and_then(Value::as_str) else {
        return ToolResult::err("Missing required argument: text");
    };
    let Some(when) = args.get("when").and_then(Value::as_str) else {
        return ToolResult::err("Missing required argument: when");
    };
    let thread_name = args
        .get("thread_name")
        .and_then(Value::as_str)
        .unwrap_or(to_id);
    if let Err(e) = ctx.config.check_thread_allowed(to_id) {
        return ToolResult::err(e);
    }
    let now_ts = crate::login::unix_now();
    let deliver_at = match when.parse::<i64>() {
        Ok(ts) if ts > now_ts => ts,
        _ => match scheduler::parse_custom_schedule_input(when, now_ts) {
            Ok(ts) => ts,
            Err(e) => return ToolResult::err(e),
        },
    };
    let uin = session_account(ctx.session).await;
    if uin.is_empty() && ctx.db_path.is_empty() {
        return ToolResult::err("Chưa đăng nhập phiên Zalo");
    }
    if let Err(error) = scheduler::validate_scheduled_message(to_id, text, deliver_at, now_ts) {
        return ToolResult::from_history_err(error, None);
    }
    let (to_id, thread_name, text) = (to_id.to_owned(), thread_name.to_owned(), text.to_owned());
    match with_history(
        uin,
        ctx.db_path,
        HistoryAccess::WriteScheduled,
        move |store, _| {
            scheduler::insert_scheduled_message(
                &store.conn,
                &to_id,
                &thread_name,
                is_group,
                &text,
                deliver_at,
                now_ts,
            )
        },
    )
    .await
    {
        Ok(Some(item)) => ToolResult::ok_json(json!({ "ok": true, "scheduled": item })),
        Ok(None) => ToolResult::err("Chưa đăng nhập phiên Zalo"),
        Err(error) => ToolResult::from_history_err(error, None),
    }
}

async fn exec_privacy(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let Some(tid) = args.get("thread_id").and_then(Value::as_str) else {
        return ToolResult::err("Missing required argument: thread_id");
    };
    if let Some(reject) = check_thread_bound(&ctx.config.bound_thread, "zalo_privacy", Some(tid)) {
        return reject;
    }
    if let Err(e) = ctx.config.check_thread_allowed(tid) {
        return ToolResult::err(e);
    }
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("status");
    let thread_id = tid.to_owned();
    let setting = match action {
        "on" => Some(true),
        "off" => Some(false),
        _ => None,
    };
    if setting.is_some() {
        if let Err(e) = ctx.config.check_write_allowed("zalo_privacy") {
            return ToolResult::err(e);
        }
    }
    match with_history(
        session_account(ctx.session).await,
        ctx.db_path,
        if setting.is_some() {
            HistoryAccess::WriteMessages
        } else {
            HistoryAccess::ReadMessages
        },
        move |store, _| match setting {
            Some(on) => {
                let val = if on { "true" } else { "false" };
                store.thread_kv_set(&thread_id, crate::thread_script::PRIVACY_KEY, val)?;
                let _ = store.push_script_log(
                    &thread_id,
                    "privacy",
                    "info",
                    &format!("MCP set llm_read_attachments={val}"),
                );
                Ok(on)
            }
            None => Ok(crate::thread_script::privacy_allowed(store, &thread_id)),
        },
    )
    .await
    {
        Ok(Some(on)) => ToolResult::ok_json(json!({
            "thread_id": tid,
            "llm_read_attachments": on,
        })),
        Ok(None) => ToolResult::err("Chưa đăng nhập phiên Zalo"),
        Err(error) => ToolResult::from_history_err(error, None),
    }
}

async fn exec_configure_autoreply(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    if ctx.config.bound_thread.is_some() {
        return ToolResult::err("wrong_thread: autoreply is global-only (run unbound --mcp)");
    }
    let action = args.get("action").and_then(Value::as_str).unwrap_or("list");
    let mut rules = load_autoreply_rules();
    match action {
        "list" => ToolResult::ok_json(json!({ "rules": rules })),
        "clear" => {
            if let Err(e) = ctx.config.check_write_allowed("zalo_configure_autoreply") {
                return ToolResult::err(e);
            }
            rules.clear();
            let _ = save_autoreply_rules(&rules);
            ToolResult::ok_json(json!({ "ok": true, "rules": rules }))
        }
        "add" => {
            if let Err(e) = ctx.config.check_write_allowed("zalo_configure_autoreply") {
                return ToolResult::err(e);
            }
            let kw = args
                .get("keyword")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let reply = args
                .get("reply_text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if kw.is_empty() || reply.is_empty() {
                return ToolResult::err("Cần cung cấp cả keyword và reply_text");
            }
            let mode = args
                .get("match_mode")
                .and_then(Value::as_str)
                .unwrap_or("contains")
                .to_string();
            let rule = AutoReplyRule {
                id: format!("rule_{}", rules.len() + 1),
                keyword: kw.to_string(),
                match_mode: mode,
                reply_text: reply.to_string(),
                enabled: true,
                scope: "all".into(),
            };
            rules.push(rule);
            if let Err(e) = save_autoreply_rules(&rules) {
                return ToolResult::err(e.to_string());
            }
            ToolResult::ok_json(json!({ "ok": true, "rules": rules }))
        }
        _ => ToolResult::err(format!("Unsupported action: {action}")),
    }
}

async fn exec_contact_tool(ctx: &ToolContext<'_>, name: &str, args: &Value) -> ToolResult {
    match name {
        "zalo_list_friends" => {
            let query = str_arg(args, "query").unwrap_or("");
            let limit = u64_arg(args, "limit", 100).clamp(1, 500) as usize;
            let refresh = bool_arg(args, "refresh", true);
            let s = ctx.session.lock().await.clone();
            let list: Vec<chat::Thread> = if refresh {
                match chat::get_friends(&s).await {
                    Ok(v) => v,
                    Err(e) => {
                        return ToolResult::err(format!("Không tải được danh bạ bạn bè: {e}"))
                    }
                }
            } else {
                match with_history(
                    session_account(ctx.session).await,
                    ctx.db_path,
                    HistoryAccess::ReadMessages,
                    |store, uin| Ok(load_account_threads(uin, store, 1)),
                )
                .await
                {
                    Ok(v) => v.unwrap_or_default(),
                    Err(e) => return ToolResult::from_history_err(e, None),
                }
            };
            let q_norm = chat::strip_vn_for_sticker_kw(query);
            let bound_hint = match resolve_bound_thread_is_group(ctx).await {
                Ok(h) => h,
                Err(e) => return ToolResult::err(e),
            };
            let mut list = list;
            list.retain(|t| {
                !t.is_group && ctx.config.is_thread_allowed_typed(&t.id, false, bound_hint)
            });
            if !q_norm.is_empty() {
                list.retain(|t| {
                    chat::strip_vn_for_sticker_kw(&t.name).contains(&q_norm)
                        || t.id.to_ascii_lowercase().contains(&q_norm)
                });
            }
            let friends: Vec<Value> = list
                .into_iter()
                .take(limit)
                .map(|t| {
                    json!({
                        "id": t.id,
                        "name": t.name,
                        "avatar": t.avatar,
                        "preview": t.preview,
                        "time": t.time,
                    })
                })
                .collect();
            ToolResult::ok_json(json!({ "friends": friends, "count": friends.len() }))
        }
        "zalo_list_groups" => {
            let query = str_arg(args, "query").unwrap_or("");
            let limit = u64_arg(args, "limit", 100).clamp(1, 500) as usize;
            let refresh = bool_arg(args, "refresh", true);
            let s = ctx.session.lock().await.clone();
            let list: Vec<chat::Thread> = if refresh {
                match chat::get_groups(&s).await {
                    Ok(v) => v,
                    Err(e) => {
                        return ToolResult::err(format!("Không tải được danh sách nhóm: {e}"))
                    }
                }
            } else {
                match with_history(
                    session_account(ctx.session).await,
                    ctx.db_path,
                    HistoryAccess::ReadMessages,
                    |store, uin| Ok(load_account_threads(uin, store, 1)),
                )
                .await
                {
                    Ok(v) => v.unwrap_or_default(),
                    Err(e) => return ToolResult::from_history_err(e, None),
                }
            };
            let q_norm = chat::strip_vn_for_sticker_kw(query);
            let bound_hint = match resolve_bound_thread_is_group(ctx).await {
                Ok(h) => h,
                Err(e) => return ToolResult::err(e),
            };
            let mut list = list;
            list.retain(|t| {
                t.is_group && ctx.config.is_thread_allowed_typed(&t.id, true, bound_hint)
            });
            if !q_norm.is_empty() {
                list.retain(|t| {
                    chat::strip_vn_for_sticker_kw(&t.name).contains(&q_norm)
                        || t.id.to_ascii_lowercase().contains(&q_norm)
                });
            }
            let groups: Vec<Value> = list
                .into_iter()
                .take(limit)
                .map(|t| {
                    json!({
                        "id": t.id,
                        "name": t.name,
                        "avatar": t.avatar,
                        "preview": t.preview,
                        "time": t.time,
                    })
                })
                .collect();
            ToolResult::ok_json(json!({ "groups": groups, "count": groups.len() }))
        }
        "zalo_get_group_info" => {
            let gid = str_arg(args, "group_id");
            if let Err(e) = check_bound_thread_typed(ctx, "zalo_get_group_info", gid, true).await {
                return ToolResult::err(e);
            }
            let Some(gid) = gid else {
                return ToolResult::err("Thiếu tham số bắt buộc: group_id");
            };
            if let Err(e) = ctx.config.check_thread_allowed(gid) {
                return ToolResult::err(e);
            }
            let clean = normalize_thread_key(gid);
            let s = ctx.session.lock().await.clone();
            match chat::fetch_group_profiles(&s, std::slice::from_ref(&clean)).await {
                Ok((info_map, removed)) => {
                    if removed.contains(&clean) {
                        return ToolResult::err(format!(
                            "Nhóm {clean} đã bị giải tán hoặc bạn không còn là thành viên"
                        ));
                    }
                    let info = info_map
                        .get(&clean)
                        .or_else(|| info_map.get(gid))
                        .cloned()
                        .unwrap_or(Value::Null);
                    ToolResult::ok_json(json!({
                        "ok": !info.is_null(),
                        "group_id": clean,
                        "info": info,
                    }))
                }
                Err(e) => ToolResult::err(format!("Lỗi lấy thông tin nhóm: {e}")),
            }
        }
        "zalo_find_user_by_phone" => {
            if ctx.config.bound_thread.is_some() {
                return ToolResult::err(
                    "wrong_thread: zalo_find_user_by_phone disabled in bound mode",
                );
            }
            let Some(phone) = str_arg(args, "phone") else {
                return ToolResult::err("Thiếu tham số bắt buộc: phone");
            };
            let s = ctx.session.lock().await.clone();
            match chat::find_user_by_phone(&s, phone).await {
                Ok(res) => ToolResult::ok_json(json!({ "ok": true, "user": res })),
                Err(e) => ToolResult::err(e.to_string()),
            }
        }
        "zalo_get_user_status" => {
            let uid = str_arg(args, "user_id");
            if let Err(e) = check_bound_thread_typed(ctx, "zalo_get_user_status", uid, false).await
            {
                return ToolResult::err(e);
            }
            let Some(uid) = uid else {
                return ToolResult::err("Thiếu tham số bắt buộc: user_id");
            };
            if let Err(e) = ctx.config.check_thread_allowed(uid) {
                return ToolResult::err(e);
            }
            let s = ctx.session.lock().await.clone();
            let friendship = chat::check_friendship_status(&s, uid)
                .await
                .unwrap_or(chat::FriendshipStatus::Unknown);
            let online = chat::get_user_online_status(&s, uid).await.ok();
            ToolResult::ok_json(json!({
                "ok": true,
                "user_id": uid,
                "friendship": friendship,
                "is_online": online.as_ref().map(|(on, _)| *on),
                "online_label": online.as_ref().map(|(_, lbl)| lbl.as_str()),
            }))
        }
        "zalo_manage_friend" => {
            if let Err(e) = ctx.config.check_write_allowed("zalo_manage_friend") {
                return ToolResult::err(e);
            }
            let uid = str_arg(args, "user_id");
            if let Err(e) = check_bound_thread_typed(ctx, "zalo_manage_friend", uid, false).await {
                return ToolResult::err(e);
            }
            let Some(action) = str_arg(args, "action") else {
                return ToolResult::err("Thiếu tham số bắt buộc: action");
            };
            let Some(uid) = uid else {
                return ToolResult::err("Thiếu tham số bắt buộc: user_id");
            };
            if let Err(e) = ctx.config.check_thread_allowed(uid) {
                return ToolResult::err(e);
            }
            let msg = str_arg(args, "message").unwrap_or("Xin chào, kết bạn với mình nhé!");
            let s = ctx.session.lock().await.clone();
            let res = match action {
                "send_request" => chat::send_friend_request(&s, uid, msg).await,
                "accept" => chat::accept_friend_request(&s, uid).await,
                "reject" => chat::reject_friend_request(&s, uid).await,
                "undo" => chat::undo_friend_request(&s, uid).await,
                other => {
                    return ToolResult::err(format!("Hành động kết bạn không hỗ trợ: {other}"))
                }
            };
            match res {
                Ok(resp) => ToolResult::ok_json(json!({
                    "ok": true,
                    "action": action,
                    "user_id": uid,
                    "response": resp,
                })),
                Err(e) => ToolResult::err(e.to_string()),
            }
        }
        _ => ToolResult::err(format!("Unknown tool: {name}")),
    }
}

/// Global (no-thread) branch of `zalo_sync_messages`, backed by the real phone-sync
/// entry point in `history_sync`. The run is serialized through the same phone-sync
/// ownership guard the GUI worker uses, and persistence targets the per-account
/// database inside `sync_phone_messages`.
async fn exec_global_sync(ctx: &ToolContext<'_>) -> ToolResult {
    if ctx.session.lock().await.login.is_none() {
        return ToolResult::err("Chưa đăng nhập phiên Zalo");
    }
    let epoch = crate::account_manager::account_epoch();
    let token = match crate::history_sync::try_begin_phone_sync(epoch, true) {
        crate::history_sync::BeginPhoneSyncOutcome::Started(token) => token,
        crate::history_sync::BeginPhoneSyncOutcome::Busy { .. } => {
            return ToolResult::err(
                "Tiến trình đồng bộ tin nhắn đang chạy, vui lòng chờ trong giây lát",
            );
        }
        crate::history_sync::BeginPhoneSyncOutcome::StaleEpoch => {
            return ToolResult::err("Phiên tài khoản đã thay đổi, thử lại sau");
        }
    };
    struct PhoneSyncRunGuard(Option<crate::history_sync::PhoneSyncRunToken>);
    impl Drop for PhoneSyncRunGuard {
        fn drop(&mut self) {
            if let Some(token) = self.0.take() {
                crate::history_sync::finish_phone_sync(token);
            }
        }
    }
    let _run_guard = PhoneSyncRunGuard(Some(token));
    let s = ctx.session.lock().await.clone();
    let uin = session_account(ctx.session).await;
    let mut threads = if uin.is_empty() {
        chat::load_threads_cache()
    } else {
        chat::load_threads_cache_for(&uin)
    };
    let poll_state = Mutex::new(chat::PollState::default());
    match crate::history_sync::sync_phone_messages(&s, &poll_state, &mut threads, |_, _| {}).await
    {
        Ok((added, synced_threads)) => ToolResult::ok_json(json!({
            "ok": true,
            "added": added,
            "synced_threads": synced_threads,
        })),
        Err(e) => ToolResult::err(format!("Lỗi đồng bộ toàn cục: {e}")),
    }
}

async fn exec_thread_tool(ctx: &ToolContext<'_>, name: &str, args: &Value) -> ToolResult {
    match name {
        "zalo_sync_messages" => {
            if let Err(e) = ctx.config.check_write_allowed("zalo_sync_messages") {
                return ToolResult::err(e);
            }
            let raw_tid = str_arg(args, "thread_id");
            let is_group = resolve_is_group_arg(args, "is_group", raw_tid);
            if let Err(e) =
                check_bound_thread_typed(ctx, "zalo_sync_messages", raw_tid, is_group).await
            {
                return ToolResult::err(e);
            }
            let Some(tid) = raw_tid else {
                return exec_global_sync(ctx).await;
            };
            if let Err(e) = ctx.config.check_thread_allowed(tid) {
                return ToolResult::err(e);
            }
            if ctx.session.lock().await.login.is_none() {
                return ToolResult::err("Chưa đăng nhập phiên Zalo");
            }
            if ctx.db_path.is_empty() {
                return ToolResult::err("Chưa xác định được cơ sở dữ liệu tài khoản");
            }
            if let Err(e) = with_history(
                session_account(ctx.session).await,
                ctx.db_path,
                HistoryAccess::WriteMessages,
                |_, _| Ok(()),
            )
            .await
            {
                return ToolResult::from_history_err(
                    e,
                    Some(&format!("Lỗi đồng bộ hội thoại {tid}")),
                );
            }
            let s = ctx.session.lock().await.clone();
            let mut t = chat::Thread {
                id: tid.to_string(),
                name: tid.to_string(),
                is_group,
                ..Default::default()
            };
            match crate::history_sync::sync_thread(&s, &mut t).await {
                Ok(added) => {
                    let msgs: Vec<StoredMessage> =
                        t.messages.iter().map(StoredMessage::from).collect();
                    let tid_owned = t.id.clone();
                    let thread_name = t.name.clone();
                    let _ = with_history(
                        session_account(ctx.session).await,
                        ctx.db_path,
                        HistoryAccess::WriteMessages,
                        move |store, _| {
                            let _ = store.upsert_thread(&store::StoredThread {
                                thread_id: tid_owned.clone(),
                                name: thread_name,
                                is_group,
                                last_ts: msgs.iter().map(|m| m.ts).max().unwrap_or(0),
                                ..Default::default()
                            });
                            for m in &msgs {
                                let _ = store.upsert_message(m);
                            }
                            Ok(())
                        },
                    )
                    .await;
                    ToolResult::ok_json(json!({
                        "ok": true,
                        "thread_id": tid,
                        "added": added,
                    }))
                }
                Err(e) => ToolResult::err(format!("Lỗi đồng bộ hội thoại {tid}: {e}")),
            }
        }
        "zalo_manage_thread" => {
            if let Err(e) = ctx.config.check_write_allowed("zalo_manage_thread") {
                return ToolResult::err(e);
            }
            let raw_tid = str_arg(args, "thread_id");
            let is_group = resolve_is_group_arg(args, "is_group", raw_tid);
            if let Err(e) =
                check_bound_thread_typed(ctx, "zalo_manage_thread", raw_tid, is_group).await
            {
                return ToolResult::err(e);
            }
            let Some(tid) = raw_tid else {
                return ToolResult::err("Thiếu tham số bắt buộc: thread_id");
            };
            if let Err(e) = ctx.config.check_thread_allowed(tid) {
                return ToolResult::err(e);
            }
            let Some(action) = str_arg(args, "action") else {
                return ToolResult::err("Thiếu tham số bắt buộc: action");
            };
            let s = ctx.session.lock().await.clone();
            let res = match action {
                "pin" => chat::update_pinned_conversation(&s, tid, is_group, true).await,
                "unpin" => chat::update_pinned_conversation(&s, tid, is_group, false).await,
                "mute" => {
                    let dur = i64_arg(args, "duration_sec").unwrap_or(-1);
                    chat::set_mute_conversation(&s, tid, is_group, dur, true).await
                }
                "unmute" => chat::set_mute_conversation(&s, tid, is_group, 0, false).await,
                "hide" => chat::set_hidden_conversation(&s, tid, is_group, true).await,
                "unhide" => chat::set_hidden_conversation(&s, tid, is_group, false).await,
                "unread" => chat::set_unread_mark(&s, tid, is_group, true).await,
                "read" => chat::set_unread_mark(&s, tid, is_group, false).await,
                "seen" => {
                    let last_id = str_arg(args, "last_msg_id").unwrap_or("");
                    chat::send_seen_v2(&s, tid, is_group, last_id).await
                }
                "typing" => chat::send_typing_indicator(&s, tid, is_group).await,
                "delete" => {
                    let last_id = str_arg(args, "last_msg_id").unwrap_or("");
                    let del_res = chat::delete_conversation(&s, tid, is_group, last_id).await;
                    if del_res.is_ok() && !ctx.db_path.is_empty() {
                        let keys = vec![
                            tid.to_string(),
                            normalize_thread_key(tid),
                            format!("group_{}", normalize_thread_key(tid)),
                        ];
                        let db_res = with_history(
                            session_account(ctx.session).await,
                            ctx.db_path,
                            HistoryAccess::WriteMessages,
                            move |store, _| {
                                for key in &keys {
                                    if let Ok(Some(_)) = thread_is_group(store, key) {
                                        store.delete_thread(key)?;
                                    }
                                }
                                Ok(())
                            },
                        )
                        .await;
                        if let Err(e) = db_res {
                            return ToolResult::from_history_err(
                                e,
                                Some("Đã xóa hội thoại trên máy chủ nhưng lỗi cập nhật SQLite cục bộ"),
                            );
                        }
                    }
                    del_res
                }
                other => {
                    return ToolResult::err(format!("Thao tác hội thoại không hợp lệ: {other}"))
                }
            };
            match res {
                Ok(resp) => ToolResult::ok_json(json!({
                    "ok": true,
                    "thread_id": tid,
                    "action": action,
                    "response": resp,
                })),
                Err(e) => ToolResult::err(e.to_string()),
            }
        }
        _ => ToolResult::err(format!("Unknown tool: {name}")),
    }
}

async fn exec_message_tool(ctx: &ToolContext<'_>, name: &str, args: &Value) -> ToolResult {
    match name {
        "zalo_forward_message" => {
            if let Err(e) = ctx.config.check_write_allowed("zalo_forward_message") {
                return ToolResult::err(e);
            }
            let raw_target = str_arg(args, "target_id");
            let target_is_group = resolve_is_group_arg(args, "target_is_group", raw_target);
            if let Err(e) =
                check_bound_thread_typed(ctx, "zalo_forward_message", raw_target, target_is_group)
                    .await
            {
                return ToolResult::err(e);
            }
            let Some(msg_id) = str_arg(args, "msg_id") else {
                return ToolResult::err("Thiếu tham số bắt buộc: msg_id");
            };
            let Some(target_id) = raw_target else {
                return ToolResult::err("Thiếu tham số bắt buộc: target_id");
            };
            if let Err(e) = ctx.config.check_thread_allowed(target_id) {
                return ToolResult::err(e);
            }
            if ctx.db_path.is_empty() {
                return ToolResult::err("Chưa đăng nhập phiên Zalo");
            }
            let loaded = match load_stored_message_typed(ctx, msg_id).await {
                Ok(v) => v,
                Err(e) => return ToolResult::from_history_err(e, None),
            };
            let Some((sm, sm_is_group)) = loaded else {
                return ToolResult::err(format!("Không tìm thấy tin nhắn {msg_id} trong lịch sử"));
            };
            let hint = match resolve_bound_thread_is_group(ctx).await {
                Ok(h) => h,
                Err(e) => return ToolResult::err(e),
            };
            if let Err(e) = check_source_message_belonging(
                ctx.config,
                "zalo_forward_message",
                &sm,
                sm_is_group,
                None,
                None,
                hint,
            ) {
                return ToolResult::err(e);
            }
            let cm = stored_message_to_chat_message(&sm);
            let s = ctx.session.lock().await.clone();
            match chat::forward_message(&s, target_id, target_is_group, &cm).await {
                Ok(resp) => {
                    let new_id = extract_resp_msg_id(&resp);
                    persist_outgoing_message(
                        ctx,
                        target_id,
                        target_is_group,
                        new_id.clone(),
                        sm.text.clone(),
                        &sm.msg_type,
                        sm.raw_json.clone(),
                    )
                    .await;
                    ToolResult::ok_json(json!({
                        "ok": true,
                        "target_id": target_id,
                        "msg_id": new_id,
                        "response": resp,
                    }))
                }
                Err(e) => ToolResult::err(e.to_string()),
            }
        }
        "zalo_react_message" => {
            if let Err(e) = ctx.config.check_write_allowed("zalo_react_message") {
                return ToolResult::err(e);
            }
            let raw_tid = str_arg(args, "thread_id");
            let is_group = resolve_is_group_arg(args, "is_group", raw_tid);
            if let Err(e) =
                check_bound_thread_typed(ctx, "zalo_react_message", raw_tid, is_group).await
            {
                return ToolResult::err(e);
            }
            let Some(tid) = raw_tid else {
                return ToolResult::err("Thiếu tham số bắt buộc: thread_id");
            };
            if let Err(e) = ctx.config.check_thread_allowed(tid) {
                return ToolResult::err(e);
            }
            let Some(msg_id) = str_arg(args, "msg_id") else {
                return ToolResult::err("Thiếu tham số bắt buộc: msg_id");
            };
            let Some(reaction) = str_arg(args, "reaction") else {
                return ToolResult::err("Thiếu tham số bắt buộc: reaction");
            };
            let loaded = match load_stored_message_typed(ctx, msg_id).await {
                Ok(v) => v,
                Err(e) => return ToolResult::from_history_err(e, None),
            };
            let sm_opt = loaded.as_ref().map(|(sm, _)| sm.clone());
            if let Some((sm, sm_is_group)) = loaded.as_ref() {
                let hint = match resolve_bound_thread_is_group(ctx).await {
                    Ok(h) => h,
                    Err(e) => return ToolResult::err(e),
                };
                if let Err(e) = check_source_message_belonging(
                    ctx.config,
                    "zalo_react_message",
                    sm,
                    *sm_is_group,
                    Some(tid),
                    Some(is_group),
                    hint,
                ) {
                    return ToolResult::err(e);
                }
            }
            let cm = sm_opt
                .as_ref()
                .map(stored_message_to_chat_message)
                .unwrap_or_else(|| ChatMessage {
                    id: msg_id.to_string(),
                    ..Default::default()
                });
            let s = ctx.session.lock().await.clone();
            match chat::send_reaction(&s, tid, is_group, &cm, reaction).await {
                Ok(resp) => ToolResult::ok_json(json!({
                    "ok": true,
                    "thread_id": tid,
                    "msg_id": msg_id,
                    "reaction": reaction,
                    "response": resp,
                })),
                Err(e) => ToolResult::err(e.to_string()),
            }
        }
        "zalo_recall_message" => {
            if let Err(e) = ctx.config.check_write_allowed("zalo_recall_message") {
                return ToolResult::err(e);
            }
            let raw_tid = str_arg(args, "thread_id");
            let is_group = resolve_is_group_arg(args, "is_group", raw_tid);
            if let Err(e) =
                check_bound_thread_typed(ctx, "zalo_recall_message", raw_tid, is_group).await
            {
                return ToolResult::err(e);
            }
            let Some(tid) = raw_tid else {
                return ToolResult::err("Thiếu tham số bắt buộc: thread_id");
            };
            if let Err(e) = ctx.config.check_thread_allowed(tid) {
                return ToolResult::err(e);
            }
            let Some(msg_id) = str_arg(args, "msg_id") else {
                return ToolResult::err("Thiếu tham số bắt buộc: msg_id");
            };
            let loaded = match load_stored_message_typed(ctx, msg_id).await {
                Ok(v) => v,
                Err(e) => return ToolResult::from_history_err(e, None),
            };
            let sm_opt = loaded.as_ref().map(|(sm, _)| sm.clone());
            if let Some((sm, sm_is_group)) = loaded.as_ref() {
                let hint = match resolve_bound_thread_is_group(ctx).await {
                    Ok(h) => h,
                    Err(e) => return ToolResult::err(e),
                };
                if let Err(e) = check_source_message_belonging(
                    ctx.config,
                    "zalo_recall_message",
                    sm,
                    *sm_is_group,
                    Some(tid),
                    Some(is_group),
                    hint,
                ) {
                    return ToolResult::err(e);
                }
            }
            let cm = sm_opt
                .as_ref()
                .map(stored_message_to_chat_message)
                .unwrap_or_else(|| ChatMessage {
                    id: msg_id.to_string(),
                    is_outgoing: true,
                    ..Default::default()
                });
            let s = ctx.session.lock().await.clone();
            match chat::recall_message(&s, tid, is_group, &cm).await {
                Ok(resp) => {
                    if let Some(mut sm) = sm_opt {
                        sm.text = "[Tin nhắn đã thu hồi]".into();
                        sm.msg_type = "chat.undo".into();
                        sm.raw_json = "{\"recalled\":true}".into();
                        let _ = with_history(
                            session_account(ctx.session).await,
                            ctx.db_path,
                            HistoryAccess::WriteMessages,
                            move |store, _| {
                                let _ = store.upsert_message(&sm);
                                Ok(())
                            },
                        )
                        .await;
                    }
                    ToolResult::ok_json(json!({
                        "ok": true,
                        "thread_id": tid,
                        "msg_id": msg_id,
                        "response": resp,
                    }))
                }
                Err(e) => ToolResult::err(e.to_string()),
            }
        }
        "zalo_delete_message" => {
            if let Err(e) = ctx.config.check_write_allowed("zalo_delete_message") {
                return ToolResult::err(e);
            }
            let raw_tid = str_arg(args, "thread_id");
            let is_group = resolve_is_group_arg(args, "is_group", raw_tid);
            if let Err(e) =
                check_bound_thread_typed(ctx, "zalo_delete_message", raw_tid, is_group).await
            {
                return ToolResult::err(e);
            }
            let Some(tid) = raw_tid else {
                return ToolResult::err("Thiếu tham số bắt buộc: thread_id");
            };
            if let Err(e) = ctx.config.check_thread_allowed(tid) {
                return ToolResult::err(e);
            }
            let Some(msg_id) = str_arg(args, "msg_id") else {
                return ToolResult::err("Thiếu tham số bắt buộc: msg_id");
            };
            let local_only = bool_arg(args, "local_only", false);
            if local_only && ctx.db_path.is_empty() {
                return ToolResult::err("Chưa có cơ sở dữ liệu cục bộ để xóa tin nhắn");
            }
            let loaded = match load_stored_message_typed(ctx, msg_id).await {
                Ok(v) => v,
                Err(e) => return ToolResult::from_history_err(e, None),
            };
            let sm_opt = loaded.as_ref().map(|(sm, _)| sm.clone());
            if let Some((sm, sm_is_group)) = loaded.as_ref() {
                let hint = match resolve_bound_thread_is_group(ctx).await {
                    Ok(h) => h,
                    Err(e) => return ToolResult::err(e),
                };
                if let Err(e) = check_source_message_belonging(
                    ctx.config,
                    "zalo_delete_message",
                    sm,
                    *sm_is_group,
                    Some(tid),
                    Some(is_group),
                    hint,
                ) {
                    return ToolResult::err(e);
                }
            }
            let mut server_resp = Value::Null;
            if !local_only {
                let cm = sm_opt
                    .as_ref()
                    .map(stored_message_to_chat_message)
                    .unwrap_or_else(|| ChatMessage {
                        id: msg_id.to_string(),
                        ..Default::default()
                    });
                let s = ctx.session.lock().await.clone();
                match chat::delete_message_for_me(&s, tid, is_group, &cm).await {
                    Ok(resp) => server_resp = resp,
                    Err(e) => return ToolResult::err(e.to_string()),
                }
            }
            let mut local_deleted = 0usize;
            if !ctx.db_path.is_empty() {
                let tid_owned = tid.to_string();
                let mid_owned = msg_id.to_string();
                let sm_tid = sm_opt.as_ref().map(|sm| sm.thread_id.clone());
                let del_res = with_history(
                    session_account(ctx.session).await,
                    ctx.db_path,
                    HistoryAccess::WriteMessages,
                    move |store, _| {
                        let key = sm_tid.clone().unwrap_or_else(|| tid_owned.clone());
                        let n = delete_message_exact(store, &key, &mid_owned)?;
                        if n == 0 && key != tid_owned {
                            return delete_message_exact(store, &tid_owned, &mid_owned);
                        }
                        Ok(n)
                    },
                )
                .await;
                match del_res {
                    Ok(Some(n)) => local_deleted = n,
                    Ok(None) => {}
                    Err(e) => {
                        if e.is::<ProfileAccessDenied>() {
                            return ToolResult::profile_access_denied();
                        }
                        return ToolResult::err(if local_only {
                            format!("Lỗi xóa tin nhắn trong SQLite cục bộ: {e}")
                        } else {
                            format!("Đã xóa trên máy chủ nhưng lỗi xóa SQLite cục bộ: {e}")
                        });
                    }
                }
                if local_deleted == 0 && (local_only || sm_opt.is_some()) {
                    return ToolResult::err(if local_only {
                        format!(
                            "Không tìm thấy tin nhắn {msg_id} trong hội thoại {tid} để xóa cục bộ"
                        )
                    } else {
                        format!(
                            "Đã xóa trên máy chủ nhưng không xóa được bản ghi cục bộ cho tin nhắn {msg_id}"
                        )
                    });
                }
            }
            ToolResult::ok_json(json!({
                "ok": true,
                "thread_id": tid,
                "msg_id": msg_id,
                "local_only": local_only,
                "local_deleted": local_deleted,
                "response": server_resp,
            }))
        }
        "zalo_search_stickers" => {
            let Some(kw) = str_arg(args, "keyword") else {
                return ToolResult::err("Thiếu tham số bắt buộc: keyword");
            };
            let limit = u64_arg(args, "limit", 12).clamp(1, 50) as usize;
            let s = ctx.session.lock().await.clone();
            match chat::search_stickers_by_keyword(&s, kw).await {
                Ok(mut items) => {
                    items.truncate(limit);
                    ToolResult::ok_json(json!({ "ok": true, "keyword": kw, "stickers": items }))
                }
                Err(e) => ToolResult::err(e.to_string()),
            }
        }
        "zalo_send_sticker" => {
            if let Err(e) = ctx.config.check_write_allowed("zalo_send_sticker") {
                return ToolResult::err(e);
            }
            let raw_to = str_arg(args, "to_id");
            let is_group = resolve_is_group_arg(args, "is_group", raw_to);
            if let Err(e) =
                check_bound_thread_typed(ctx, "zalo_send_sticker", raw_to, is_group).await
            {
                return ToolResult::err(e);
            }
            let Some(to_id) = raw_to else {
                return ToolResult::err("Thiếu tham số bắt buộc: to_id");
            };
            if let Err(e) = ctx.config.check_thread_allowed(to_id) {
                return ToolResult::err(e);
            }
            let Some(sticker_id) = args.get("sticker_id").and_then(Value::as_u64) else {
                return ToolResult::err("Thiếu tham số bắt buộc: sticker_id");
            };
            let Some(cate_id) = args.get("cate_id").and_then(Value::as_u64) else {
                return ToolResult::err("Thiếu tham số bắt buộc: cate_id");
            };
            let sticker_type = u64_arg(args, "sticker_type", 7) as u32;
            let s = ctx.session.lock().await.clone();
            match chat::send_sticker(&s, to_id, sticker_id, cate_id, sticker_type, is_group).await {
                Ok(resp) => {
                    let msg_id = extract_resp_msg_id(&resp);
                    persist_outgoing_message(
                        ctx,
                        to_id,
                        is_group,
                        msg_id.clone(),
                        "[Nhãn dán]".into(),
                        "chat.sticker",
                        json!({
                            "stickerId": sticker_id,
                            "cateId": cate_id,
                            "type": sticker_type,
                        })
                        .to_string(),
                    )
                    .await;
                    ToolResult::ok_json(json!({
                        "ok": true,
                        "to_id": to_id,
                        "msg_id": msg_id,
                        "response": resp,
                    }))
                }
                Err(e) => ToolResult::err(e.to_string()),
            }
        }
        _ => ToolResult::err(format!("Unknown tool: {name}")),
    }
}

async fn exec_file_tool(ctx: &ToolContext<'_>, name: &str, args: &Value) -> ToolResult {
    match name {
        "zalo_send_file" => {
            if let Err(e) = ctx.config.check_write_allowed("zalo_send_file") {
                return ToolResult::err(e);
            }
            let raw_to = str_arg(args, "to_id");
            let is_group = resolve_is_group_arg(args, "is_group", raw_to);
            if let Err(e) = check_bound_thread_typed(ctx, "zalo_send_file", raw_to, is_group).await
            {
                return ToolResult::err(e);
            }
            let Some(to_id) = raw_to else {
                return ToolResult::err("Thiếu tham số bắt buộc: to_id");
            };
            if let Err(e) = ctx.config.check_thread_allowed(to_id) {
                return ToolResult::err(e);
            }
            let caption = str_arg(args, "caption").unwrap_or("");
            let mut temp_dir_guard: Option<PathBuf> = None;
            let target_path: PathBuf = if let Some(raw_path) = str_arg(args, "file_path") {
                match ctx.config.validate_upload_path(raw_path) {
                    Ok(p) => p,
                    Err(e) => return ToolResult::err(e),
                }
            } else if let Some(b64) = str_arg(args, "content_base64") {
                use base64::Engine as _;
                let decoded = match base64::engine::general_purpose::STANDARD.decode(b64.trim()) {
                    Ok(b) => b,
                    Err(e) => return ToolResult::err(format!("content_base64 không hợp lệ: {e}")),
                };
                if decoded.is_empty() {
                    return ToolResult::err("Tệp base64 rỗng (0 byte)");
                }
                if decoded.len() as u64 > ctx.config.max_upload_bytes {
                    return ToolResult::err(format!(
                        "Tệp base64 vượt quá giới hạn {} byte",
                        ctx.config.max_upload_bytes
                    ));
                }
                let raw_name = str_arg(args, "file_name").unwrap_or("attachment.bin");
                let safe_name = chat::resolve_attachment_file_name(Some(raw_name), raw_name, "");
                let nonce = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                let tmp_dir = std::env::temp_dir().join(format!(
                    "ctdozlite-mcp-upload-{}-{nonce}",
                    std::process::id()
                ));
                let tmp_file = tmp_dir.join(&safe_name);
                let dir_clone = tmp_dir.clone();
                let file_clone = tmp_file.clone();
                let write_res = tokio::task::spawn_blocking(move || {
                    std::fs::create_dir_all(&dir_clone)?;
                    crate::data_dir::write_private_atomic(&file_clone, &decoded)
                })
                .await;
                if let Err(e) = write_res.unwrap_or_else(|e| Err(anyhow::anyhow!("{e}"))) {
                    let _ = std::fs::remove_dir_all(&tmp_dir);
                    return ToolResult::err(format!("Không tạo được tệp tạm để gửi: {e}"));
                }
                temp_dir_guard = Some(tmp_dir);
                tmp_file
            } else {
                return ToolResult::err("Cần cung cấp file_path hoặc content_base64");
            };
            let s = ctx.session.lock().await.clone();
            let send_res = chat::send_attachment(&s, to_id, is_group, &target_path, caption).await;
            if let Some(ref tmp) = temp_dir_guard {
                let _ = std::fs::remove_dir_all(tmp);
            }
            match send_res {
                Ok((resp, cm)) => {
                    let mut sm = StoredMessage::from(&cm);
                    sm.thread_id = to_id.to_string();
                    let sm_clone = sm.clone();
                    let _ = with_history(
                        session_account(ctx.session).await,
                        ctx.db_path,
                        HistoryAccess::WriteMessages,
                        move |store, _| {
                            let _ = store.upsert_thread(&store::StoredThread {
                                thread_id: sm_clone.thread_id.clone(),
                                name: sm_clone.thread_id.clone(),
                                is_group,
                                last_ts: sm_clone.ts,
                                ..Default::default()
                            });
                            let _ = store.upsert_message(&sm_clone);
                            Ok(())
                        },
                    )
                    .await;
                    ToolResult::ok_json(json!({
                        "ok": true,
                        "to_id": to_id,
                        "msg_id": cm.id,
                        "text": cm.text,
                        "file_url": cm.link_url,
                        "file_title": cm.link_title,
                        "response": resp,
                    }))
                }
                Err(e) => ToolResult::err(e.to_string()),
            }
        }
        "zalo_list_attachments" => {
            let thread_id = str_arg(args, "thread_id");
            let explicit_is_group = match args.get("is_group") {
                None | Some(Value::Null) => None,
                Some(Value::Bool(b)) => Some(*b),
                Some(_) => return ToolResult::err("Tham số is_group phải là boolean"),
            };
            if let Some(tid) = thread_id {
                if let Err(e) = ctx.config.check_thread_allowed(tid) {
                    return ToolResult::err(e);
                }
            }
            let bound_hint = if ctx.config.bound_thread.is_some() {
                match resolve_bound_thread_is_group(ctx).await {
                    Ok(h) => h,
                    Err(e) => return ToolResult::err(e),
                }
            } else {
                None
            };
            let expected_is_group = if ctx.config.bound_thread.is_some() {
                let eff = explicit_is_group.unwrap_or_else(|| {
                    if thread_id.is_some_and(is_group_thread_alias) {
                        true
                    } else {
                        bound_hint.unwrap_or(false)
                    }
                });
                if let Err(e) = ctx.config.check_thread_bound_typed_with_hint(
                    "zalo_list_attachments",
                    thread_id,
                    eff,
                    bound_hint,
                ) {
                    return ToolResult::err(e);
                }
                Some(eff)
            } else if thread_id.is_some_and(is_group_thread_alias) {
                if explicit_is_group == Some(false) {
                    return ToolResult::err("Tham số is_group=false xung đột với tiền tố group_");
                }
                Some(true)
            } else {
                explicit_is_group
            };
            let kind = str_arg(args, "kind").map(str::to_string);
            let limit = u64_arg(args, "limit", 50).clamp(1, 200) as usize;
            let offset = u64_arg(args, "offset", 0) as usize;
            if ctx.db_path.is_empty() {
                return ToolResult::ok_json(json!({
                    "ok": true,
                    "count": 0,
                    "attachments": [],
                }));
            }
            let tid_owned = thread_id.map(str::to_string);
            let cfg = ctx.config.clone();
            match with_history(
                session_account(ctx.session).await,
                ctx.db_path,
                HistoryAccess::ReadMessages,
                move |store, _| {
                    list_attachments_on_store(
                        store,
                        tid_owned.as_deref(),
                        expected_is_group,
                        kind.as_deref(),
                        limit,
                        offset,
                        |tid, is_group| cfg.is_thread_allowed_typed(tid, is_group, bound_hint),
                    )
                },
            )
            .await
            {
                Ok(Some(list)) => ToolResult::ok_json(json!({
                    "ok": true,
                    "count": list.len(),
                    "attachments": list,
                })),
                Ok(None) => ToolResult::ok_json(json!({
                    "ok": true,
                    "count": 0,
                    "attachments": [],
                })),
                Err(e) => ToolResult::from_history_err(e, Some("Lỗi truy vấn tệp đính kèm")),
            }
        }
        "zalo_download_file" => {
            if let Err(e) = ctx.config.check_write_allowed("zalo_download_file") {
                return ToolResult::err(e);
            }
            let msg_id = str_arg(args, "msg_id");
            let mut target_url = str_arg(args, "url").map(str::to_string);
            let mut suggested_name = str_arg(args, "file_name").map(str::to_string);
            let return_image = bool_arg(args, "return_image", false);
            let include_base64 = bool_arg(args, "include_base64", false);
            let inline_consent: bool;
            if let Some(mid) = msg_id {
                if ctx.db_path.is_empty() {
                    return ToolResult::err("Chưa đăng nhập phiên Zalo");
                }
                let mid_owned = mid.to_string();
                let loaded = match with_history(
                    session_account(ctx.session).await,
                    ctx.db_path,
                    HistoryAccess::ReadMessages,
                    move |st, _| {
                        let Some(sm) = stored_message_by_id(st, &mid_owned)? else {
                            return Ok(None);
                        };
                        let allowed_read = crate::thread_script::privacy_allowed(st, &sm.thread_id);
                        let sm_is_group = thread_is_group(st, &sm.thread_id)?;
                        Ok(Some((sm, allowed_read, sm_is_group)))
                    },
                )
                .await
                {
                    Ok(res) => res.flatten(),
                    Err(e) => return ToolResult::from_history_err(e, None),
                };
                let Some((sm, allowed_read, sm_is_group_opt)) = loaded else {
                    return ToolResult::err(format!("Không tìm thấy tin nhắn {mid} trong lịch sử"));
                };
                let sm_is_group =
                    sm_is_group_opt.unwrap_or_else(|| is_group_thread_alias(&sm.thread_id));
                if let Err(e) = check_bound_thread_typed(
                    ctx,
                    "zalo_download_file",
                    Some(&sm.thread_id),
                    sm_is_group,
                )
                .await
                {
                    return ToolResult::err(e);
                }
                if let Err(e) = ctx.config.check_thread_allowed(&sm.thread_id) {
                    return ToolResult::err(e);
                }
                let att_opt = extract_attachment_info(&sm);
                let url_overridden = target_url.as_deref().is_some_and(|req_url| {
                    att_opt.as_ref().is_none_or(|att| {
                        att.url.trim().is_empty() || att.url.trim() != req_url.trim()
                    })
                });
                if url_overridden && ctx.config.bound_thread.is_some() {
                    return ToolResult::err(
                        "wrong_thread: zalo_download_file không cho phép ghi đè url khác tệp đính kèm trong chế độ bound",
                    );
                }
                inline_consent = !url_overridden && allowed_read;
                if let Some(att) = att_opt {
                    if target_url.is_none() && !att.url.is_empty() {
                        target_url = Some(att.url);
                    }
                    if suggested_name.is_none() {
                        suggested_name = Some(att.file_name);
                    }
                }
            } else if ctx.config.bound_thread.is_some() {
                return ToolResult::err(
                    "wrong_thread: zalo_download_file requires msg_id in bound mode",
                );
            } else {
                inline_consent = false;
            }
            let Some(url) = target_url.filter(|u| !u.is_empty()) else {
                return ToolResult::err(
                    "Thiếu URL tải tệp (không tìm thấy url trong tham số hoặc tin nhắn)",
                );
            };
            if let Err(e) = validate_download_url_static(&url) {
                return ToolResult::err(e);
            }
            let file_name = chat::resolve_attachment_file_name(
                suggested_name.as_deref(),
                suggested_name.as_deref().unwrap_or(""),
                &url,
            );
            let s = ctx.session.lock().await.clone();
            let bytes =
                match download_bytes_ssrf_safe(&s, &url, ctx.config.max_download_bytes as usize)
                    .await
                {
                    Ok(b) => b,
                    Err(e) => return ToolResult::err(e),
                };
            let cfg = ctx.config.clone();
            let fname_clone = file_name.clone();
            let bytes_clone = bytes.clone();
            let save_res = tokio::task::spawn_blocking(move || {
                cfg.write_unique_download_bytes(&fname_clone, &bytes_clone)
            })
            .await;
            let dest_path = match save_res {
                Ok(Ok(p)) => p,
                Ok(Err(e)) => return ToolResult::err(e),
                Err(e) => return ToolResult::err(format!("Lỗi tác vụ lưu tệp: {e}")),
            };
            let mime_opt = infer_mime_type(&file_name, &bytes);
            let mut payload = json!({
                "ok": true,
                "file_name": dest_path.file_name().and_then(|n| n.to_str()).unwrap_or(&file_name),
                "saved_path": dest_path.display().to_string(),
                "bytes": bytes.len(),
                "mime_type": mime_opt,
                "llm_read_attachments": inline_consent,
            });
            if !inline_consent && (include_base64 || return_image) {
                payload["inline_omitted_reason"] = json!(
                    "Quyền riêng tư (llm_read_attachments) đang tắt hoặc không có ngữ cảnh hội thoại; tệp chỉ được lưu vào đĩa"
                );
            }
            const MAX_INLINE_BYTES: usize = 4 * 1024 * 1024;
            use base64::Engine as _;
            if inline_consent && include_base64 && bytes.len() <= MAX_INLINE_BYTES {
                payload["base64"] = json!(base64::engine::general_purpose::STANDARD.encode(&bytes));
            }
            if inline_consent && return_image && bytes.len() <= MAX_INLINE_BYTES {
                if let Some(mime) = mime_opt {
                    return ToolResult::ok_with_image(
                        payload,
                        base64::engine::general_purpose::STANDARD.encode(&bytes),
                        mime,
                    );
                }
            }
            ToolResult::ok_json(payload)
        }
        _ => ToolResult::err(format!("Unknown tool: {name}")),
    }
}

/// Outcome of a scoped scheduled-message cancellation attempt.
enum ScheduledCancelOutcome {
    Cancelled,
    NotFoundOrDisallowed,
    Sending,
}

async fn exec_automation_tool(ctx: &ToolContext<'_>, name: &str, args: &Value) -> ToolResult {
    match name {
        "zalo_manage_scheduled" => {
            let Some(action) = str_arg(args, "action") else {
                return ToolResult::err("Tham số bắt buộc: action");
            };
            match action {
                "list" => {
                    let tid = str_arg(args, "thread_id").map(str::to_string);
                    let explicit_is_group = match args.get("is_group") {
                        None | Some(Value::Null) => None,
                        Some(Value::Bool(b)) => Some(*b),
                        Some(_) => return ToolResult::err("Tham số is_group phải là boolean"),
                    };
                    if let Some(ref t) = tid {
                        if let Err(e) = ctx.config.check_thread_allowed(t) {
                            return ToolResult::err(e);
                        }
                    }
                    let tid_query = tid.clone();
                    let bound_hint = match resolve_bound_thread_is_group(ctx).await {
                        Ok(h) => h,
                        Err(e) => return ToolResult::err(e),
                    };
                    match with_history(
                        session_account(ctx.session).await,
                        ctx.db_path,
                        HistoryAccess::ReadScheduled,
                        move |st, _| {
                            scheduler::list_pending_scheduled_on(&st.conn, tid_query.as_deref())
                        },
                    )
                    .await
                    {
                        Ok(Some(mut list)) => {
                            list.retain(|item| {
                                ctx.config.is_thread_allowed_typed(
                                    &item.thread_id,
                                    item.is_group,
                                    bound_hint,
                                ) && explicit_is_group.is_none_or(|g| item.is_group == g)
                            });
                            ToolResult::ok_json(json!({ "ok": true, "scheduled": list }))
                        }
                        Ok(None) => ToolResult::ok_json(json!({ "ok": true, "scheduled": [] })),
                        Err(e) if e.is::<ProfileAccessDenied>() => {
                            ToolResult::profile_access_denied()
                        }
                        Err(e) => ToolResult::operational_err(e.to_string()),
                    }
                }
                "cancel" => {
                    if let Err(e) = ctx
                        .config
                        .check_write_allowed("zalo_manage_scheduled:cancel")
                    {
                        return ToolResult::err(e);
                    }
                    let Some(id) = i64_arg(args, "id") else {
                        return ToolResult::err("Thiếu tham số bắt buộc: id");
                    };
                    if ctx.db_path.is_empty() {
                        return ToolResult::err("Chưa đăng nhập phiên Zalo");
                    }
                    let bound_hint = match resolve_bound_thread_is_group(ctx).await {
                        Ok(h) => h,
                        Err(e) => return ToolResult::err(e),
                    };
                    let cfg = ctx.config.clone();
                    match with_history(
                        session_account(ctx.session).await,
                        ctx.db_path,
                        HistoryAccess::WriteScheduled,
                        move |st, _| {
                            let items = scheduler::list_pending_scheduled_on(&st.conn, None)?;
                            let Some(item) = items.into_iter().find(|item| item.id == id) else {
                                return Ok(ScheduledCancelOutcome::NotFoundOrDisallowed);
                            };
                            if !cfg.is_thread_allowed_typed(
                                &item.thread_id,
                                item.is_group,
                                bound_hint,
                            ) {
                                return Ok(ScheduledCancelOutcome::NotFoundOrDisallowed);
                            }
                            if item.status == "sending" {
                                return Ok(ScheduledCancelOutcome::Sending);
                            }
                            let cancelled = scheduler::cancel_scheduled_message_on(&st.conn, id)?;
                            Ok(if cancelled {
                                ScheduledCancelOutcome::Cancelled
                            } else {
                                ScheduledCancelOutcome::NotFoundOrDisallowed
                            })
                        },
                    )
                    .await
                    {
                        Ok(Some(ScheduledCancelOutcome::Cancelled)) => ToolResult::ok_json(json!({
                            "ok": true,
                            "id": id,
                            "cancelled": true,
                        })),
                        Ok(Some(ScheduledCancelOutcome::NotFoundOrDisallowed)) => {
                            ToolResult::ok_json(json!({
                                "ok": true,
                                "id": id,
                                "cancelled": false,
                            }))
                        }
                        Ok(Some(ScheduledCancelOutcome::Sending)) => {
                            ToolResult::err("Tin nhắn hẹn giờ đang được gửi, không thể hủy")
                        }
                        Ok(None) => ToolResult::err("Chưa đăng nhập phiên Zalo"),
                        Err(e) => ToolResult::from_history_err(e, Some("Lỗi hủy lịch hẹn")),
                    }
                }
                other => ToolResult::err(format!("Hành động lịch hẹn không hợp lệ: {other}")),
            }
        }
        _ => ToolResult::err(format!("Unknown tool: {name}")),
    }
}

/// Validate the live session against the Zalo server (`valid` / `expired` / `unreachable`).
async fn exec_validate_session(runtime: &Arc<McpRuntime>) -> ToolResult {
    use crate::session::SessionStatus;
    let ctx = runtime.snapshot_session_context().await;
    let mut s = ctx.session.clone();
    let status = s.session_status().await;
    let status_str = match status {
        SessionStatus::Valid => {
            if let Ok(resp) = crate::login::get_server_info(&s).await {
                if let Some(d) = resp.get("data") {
                    s.apply_server_info(d);
                    let mut lock = runtime.session.lock().await;
                    if runtime.current_session_gen() == ctx.gen {
                        lock.domains = s.domains.clone();
                    }
                }
            }
            "valid"
        }
        SessionStatus::Expired => "expired",
        SessionStatus::Unreachable => "unreachable",
    };
    ToolResult::ok_json(json!({ "ok": status.is_valid(), "status": status_str }))
}

/// Who owns the live session for a session-mutating MCP tool.
enum SessionRoute {
    /// A daemon worker owns the session; the sender queues commands on it.
    Daemon(tokio::sync::mpsc::UnboundedSender<crate::gui::worker::WorkerCmd>),
    /// This MCP process owns the session and mutates it directly.
    Direct,
}

/// Pick the session route for `runtime`: a daemon worker handle means the
/// embedded MCP server must not touch the shared session itself.
fn session_route(runtime: &McpRuntime) -> SessionRoute {
    match runtime.daemon_worker_tx() {
        Some(tx) => SessionRoute::Daemon(tx),
        None => SessionRoute::Direct,
    }
}

/// Vietnamese refusal for MCP QR login tools inside the daemon: the daemon's
/// own QR task requests, scans, confirms and installs the session in one flow,
/// so a second MCP-driven flow would race it on the shared session.
const DAEMON_QR_LOGIN_OWNED_BY_APP: &str = "Đăng nhập QR trong tiến trình nền do cửa sổ ctdozlite quản lý: hãy mở cửa sổ ứng dụng để quét mã đăng nhập, rồi dùng zalo_status để kiểm tra phiên.";

/// Start a QR login flow, stash it in `runtime.pending_qr`, and return the QR image block.
async fn exec_login_qr_start(runtime: &Arc<McpRuntime>, args: &Value) -> ToolResult {
    if runtime.config.bound_thread.is_some() {
        return ToolResult::err(
            "wrong_thread: zalo_login_qr_start disabled in bound mode (run unbound --mcp)",
        );
    }
    if runtime.config.single_request {
        return ToolResult::err(
            "Đăng nhập QR 2 bước không khả dụng ở chế độ single-request; hãy dùng MCP server/REST liên tục hoặc đăng nhập trước qua TUI",
        );
    }
    if let Err(e) = runtime.config.check_write_allowed("zalo_login_qr_start") {
        return ToolResult::err(e);
    }
    if matches!(session_route(runtime), SessionRoute::Daemon(_)) {
        return ToolResult::err(DAEMON_QR_LOGIN_OWNED_BY_APP);
    }
    let lang = str_arg(args, "language").unwrap_or("vi");
    let s = runtime.session.lock().await.clone();
    match crate::qr::request_qr(&s, lang).await {
        Ok(q) => {
            *runtime.pending_qr.lock().await = Some(q.clone());
            let img_res = if let Some(payload) = q.payload().map(str::to_string) {
                tokio::task::spawn_blocking(move || encode_qr_png_b64(&payload))
                    .await
                    .ok()
                    .and_then(Result::ok)
            } else {
                q.base64_png.as_ref().map(|b64| (b64.clone(), 0))
            };
            let meta = json!({
                "ok": true,
                "qr_timeout_secs": q.qr_timeout,
                "qr_payload": q.qr_payload,
                "message": "Quét mã QR bằng ứng dụng Zalo trên điện thoại rồi gọi zalo_login_qr_complete."
            });
            if let Some((b64, side)) = img_res {
                let mut full_meta = meta;
                if side > 0 {
                    full_meta["image_size_px"] = json!(side);
                }
                ToolResult::ok_with_image(full_meta, b64, "image/png")
            } else {
                ToolResult::ok_json(meta)
            }
        }
        Err(e) => ToolResult::err(format!("Không thể tạo mã QR: {e}")),
    }
}

/// Finish the pending QR login flow, persist `session.json`, and install the new session.
async fn exec_login_qr_complete(runtime: &Arc<McpRuntime>) -> ToolResult {
    if runtime.config.bound_thread.is_some() {
        return ToolResult::err(
            "wrong_thread: zalo_login_qr_complete disabled in bound mode (run unbound --mcp)",
        );
    }
    if runtime.config.single_request {
        return ToolResult::err(
            "Đăng nhập QR 2 bước không khả dụng ở chế độ single-request; hãy dùng MCP server/REST liên tục hoặc đăng nhập trước qua TUI",
        );
    }
    if let Err(e) = runtime.config.check_write_allowed("zalo_login_qr_complete") {
        return ToolResult::err(e);
    }
    if matches!(session_route(runtime), SessionRoute::Daemon(_)) {
        return ToolResult::err(DAEMON_QR_LOGIN_OWNED_BY_APP);
    }
    let Some(q) = runtime.pending_qr.lock().await.clone() else {
        return ToolResult::err("Chưa có mã QR nào được tạo — hãy gọi zalo_login_qr_start trước");
    };
    let mut s = runtime.session.lock().await.clone();
    let scanned = match crate::qr::wait_for_scan(&s, &q).await {
        Ok(v) => v,
        Err(e) => return ToolResult::err(format!("Chờ quét QR thất bại: {e}")),
    };
    let confirmed = match crate::qr::confirm(&s, &q).await {
        Ok(v) => v,
        Err(e) => return ToolResult::err(format!("Xác nhận đăng nhập QR thất bại: {e}")),
    };
    if let Some(sek) = crate::qr::extract_zpw_sek(&confirmed) {
        s.set_zpw_sek(sek);
    }
    let info = match crate::login::get_login_info(&s).await {
        Ok(v) => v,
        Err(e) => return ToolResult::err(format!("Lỗi lấy thông tin phiên sau QR: {e}")),
    };
    if let Some(sek) = crate::qr::extract_zpw_sek(&info) {
        s.set_zpw_sek(sek);
    }
    if let Some(cfg) = info.get("data") {
        crate::login::apply_login_config(&mut s, cfg);
        s.apply_server_info(cfg);
    } else {
        return ToolResult::err("getLoginInfo không trả về dữ liệu phiên");
    }
    let save_res = {
        let s_save = s.clone();
        tokio::task::spawn_blocking(move || s_save.save_to_file("session.json")).await
    };
    if let Ok(Err(e)) = save_res {
        return ToolResult::err(format!(
            "Đăng nhập thành công nhưng lỗi lưu session.json: {e}"
        ));
    }
    let uin = s.login.as_ref().map(|l| l.uin.clone()).unwrap_or_default();
    if !uin.is_empty() {
        crate::account_manager::set_active_uin(&uin);
    }
    let display_name = s
        .login
        .as_ref()
        .map(|l| l.display_name.clone())
        .unwrap_or_default();
    let scanned_name = scanned
        .get("display_name")
        .or_else(|| scanned.get("displayName"))
        .and_then(Value::as_str)
        .unwrap_or(&display_name)
        .to_string();
    runtime.replace_session(s).await;
    *runtime.pending_qr.lock().await = None;
    runtime.events.publish(
        "session_logged_in",
        None,
        json!({ "uin": uin, "display_name": display_name }),
    );
    ToolResult::ok_json(json!({
        "ok": true,
        "uin": uin,
        "display_name": display_name,
        "scanned_name": scanned_name,
    }))
}

/// List saved accounts or switch the active account (`list` / `switch`).
async fn exec_accounts(runtime: &Arc<McpRuntime>, args: &Value) -> ToolResult {
    if runtime.config.bound_thread.is_some() {
        return ToolResult::err(
            "wrong_thread: zalo_accounts disabled in bound mode (run unbound --mcp)",
        );
    }
    let action = str_arg(args, "action").unwrap_or("list");
    let current_uin = {
        let s = runtime.session.lock().await;
        s.login.as_ref().map(|l| l.uin.clone()).unwrap_or_default()
    };
    match action {
        "list" => {
            let accounts = tokio::task::spawn_blocking(move || {
                crate::account_manager::list_saved_accounts(&current_uin)
            })
            .await
            .unwrap_or_default();
            ToolResult::ok_json(json!({ "ok": true, "accounts": accounts }))
        }
        "switch" => {
            if let Err(e) = runtime.config.check_write_allowed("zalo_accounts:switch") {
                return ToolResult::err(e);
            }
            let Some(target) = str_arg(args, "target_uin").map(str::to_string) else {
                return ToolResult::err("Thiếu tham số bắt buộc: target_uin");
            };
            if !crate::account_manager::is_safe_uin(&target) {
                return ToolResult::err("Target UIN không hợp lệ");
            }
            if let SessionRoute::Daemon(tx) = session_route(runtime) {
                return queue_daemon_account_switch(&tx, &target);
            }
            let cur = current_uin.clone();
            let tgt = target.clone();
            let switch_res = tokio::task::spawn_blocking(move || {
                crate::account_manager::switch_to_account(&cur, &tgt)
            })
            .await;
            match switch_res {
                Ok(Ok(())) => {
                    let mut fresh = {
                        let s = runtime.session.lock().await;
                        Session::new(s.verbose, s.dump, s.dump_raw).unwrap_or_else(|_| s.clone())
                    };
                    if let Err(e) = fresh.load_from_file("session.json") {
                        return ToolResult::err(format!(
                            "Không nạp được session sau khi chuyển tài khoản: {e}"
                        ));
                    }
                    let uin = fresh
                        .login
                        .as_ref()
                        .map(|l| l.uin.clone())
                        .unwrap_or_default();
                    if !uin.is_empty() {
                        crate::account_manager::set_active_uin(&uin);
                    }
                    let name = fresh
                        .login
                        .as_ref()
                        .map(|l| l.display_name.clone())
                        .unwrap_or_default();
                    runtime.replace_session(fresh).await;
                    runtime.events.publish(
                        "account_switched",
                        None,
                        json!({ "uin": uin, "display_name": name }),
                    );
                    ToolResult::ok_json(json!({
                        "ok": true,
                        "switched_to": uin,
                        "display_name": name,
                    }))
                }
                Ok(Err(e)) => ToolResult::err(e.to_string()),
                Err(e) => ToolResult::err(format!("Lỗi tác vụ chuyển tài khoản: {e}")),
            }
        }
        other => ToolResult::err(format!("Hành động không hợp lệ: {other}")),
    }
}

/// Queue an account switch on the daemon worker that owns the live session.
///
/// The worker runs the same switch as the GUI account menu: it snapshots the
/// current account, reloads the target session, resets poll state and thread
/// caches and emits `AccountSwitched` (or `AccountSwitchFailed`) to attached
/// viewers. Mutating the shared session from MCP instead would desync the
/// worker poll loop and any attached GUI viewer, so this path only queues the
/// request and reports it; `zalo_status` shows the active account afterwards.
fn queue_daemon_account_switch(
    tx: &tokio::sync::mpsc::UnboundedSender<crate::gui::worker::WorkerCmd>,
    target: &str,
) -> ToolResult {
    if tx
        .send(crate::gui::worker::WorkerCmd::SwitchAccount {
            target_uin: target.to_string(),
        })
        .is_err()
    {
        return ToolResult::err("Tiến trình nền đã dừng; không thể chuyển tài khoản");
    }
    ToolResult::ok_json(json!({
        "ok": true,
        "queued": true,
        "switching_to": target,
        "message": "Đã gửi yêu cầu chuyển tài khoản tới tiến trình nền; dùng zalo_status để kiểm tra tài khoản đang hoạt động.",
    }))
}

/// Read buffered events (`wait=false`) or long-poll for new events (`wait=true`), scope-filtered.
async fn exec_events_tool(runtime: &Arc<McpRuntime>, args: &Value, wait: bool) -> ToolResult {
    let tool = if wait {
        "zalo_wait_for_events"
    } else {
        "zalo_get_events"
    };
    let since_cursor = u64_arg(args, "since_cursor", 0);
    let limit = u64_arg(args, "limit", if wait { 20 } else { 50 }).clamp(1, 200) as usize;
    let thread_id = str_arg(args, "thread_id");
    let explicit_is_group = match args.get("is_group") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => return ToolResult::err("Tham số is_group phải là boolean"),
    };
    if let Some(tid) = thread_id {
        if let Err(e) = runtime.config.check_thread_allowed(tid) {
            return ToolResult::err(e);
        }
    }
    let bound_hint = if runtime.config.bound_thread.is_some() {
        match runtime.resolve_bound_thread_is_group().await {
            Ok(h) => h,
            Err(e) => return ToolResult::err(e),
        }
    } else {
        None
    };
    if let Some(tid) = thread_id {
        if runtime.config.bound_thread.is_some() {
            let bound_is_explicit_group = runtime
                .config
                .bound_thread
                .as_deref()
                .is_some_and(is_group_thread_alias);
            let eff = explicit_is_group.unwrap_or_else(|| {
                if is_group_thread_alias(tid) {
                    true
                } else if bound_is_explicit_group {
                    false
                } else {
                    bound_hint.unwrap_or(false)
                }
            });
            if let Err(e) =
                runtime
                    .config
                    .check_thread_bound_typed_with_hint(tool, Some(tid), eff, bound_hint)
            {
                return ToolResult::err(e);
            }
        }
    }
    let kinds: Option<Vec<String>> = args.get("kinds").and_then(Value::as_array).map(|arr| {
        arr.iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect()
    });
    if wait {
        let timeout_ms = u64_arg(args, "timeout_ms", 15_000).min(30_000);
        let (events, latest_cursor) = runtime
            .events
            .wait_for_events_filtered(
                since_cursor,
                kinds.as_deref(),
                thread_id,
                limit,
                timeout_ms,
                |ev| {
                    runtime.is_event_permitted(ev, bound_hint)
                        && explicit_is_group.is_none_or(|g| ev.is_group == Some(g))
                },
            )
            .await;
        let next_cursor = events
            .last()
            .map(|ev| ev.cursor)
            .unwrap_or_else(|| since_cursor.max(latest_cursor));
        ToolResult::ok_json(json!({
            "ok": true,
            "latest_cursor": latest_cursor,
            "next_cursor": next_cursor,
            "timed_out": events.is_empty(),
            "events": events,
        }))
    } else {
        let (events, latest_cursor) = runtime.events.events_since_filtered(
            since_cursor,
            kinds.as_deref(),
            thread_id,
            limit,
            |ev| {
                runtime.is_event_permitted(ev, bound_hint)
                    && explicit_is_group.is_none_or(|g| ev.is_group == Some(g))
            },
        );
        let next_cursor = events
            .last()
            .map(|ev| ev.cursor)
            .unwrap_or_else(|| since_cursor.max(latest_cursor));
        ToolResult::ok_json(json!({
            "ok": true,
            "latest_cursor": latest_cursor,
            "next_cursor": next_cursor,
            "events": events,
        }))
    }
}

fn is_forbidden_ipv4(v4: std::net::Ipv4Addr) -> bool {
    let oct = v4.octets();
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_unspecified()
        || v4.is_broadcast()
        || v4.is_multicast()
        || v4.is_documentation()
        || oct[0] == 0
        || (oct[0] == 100 && (64..=127).contains(&oct[1]))
        || (oct[0] == 192 && oct[1] == 0 && oct[2] == 0)
        || (oct[0] == 198 && (18..=19).contains(&oct[1]))
        || oct[0] >= 240
}

/// Return `true` when `ip` targets loopback, RFC1918, link-local/metadata, CGNAT, ULA, or special-use ranges.
pub fn is_forbidden_ssrf_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => is_forbidden_ipv4(v4),
        std::net::IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped().or_else(|| v6.to_ipv4()) {
                return is_forbidden_ipv4(mapped);
            }
            let segs = v6.segments();
            if segs[0] == 0x2002 {
                let embedded =
                    std::net::Ipv4Addr::from(((u32::from(segs[1])) << 16) | u32::from(segs[2]));
                if is_forbidden_ipv4(embedded) {
                    return true;
                }
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (segs[0] & 0xfe00) == 0xfc00
                || (segs[0] & 0xffc0) == 0xfe80
                || (segs[0] & 0xffc0) == 0xfec0
                || (segs[0] == 0x2001 && segs[1] == 0x0db8)
                || (segs[0] == 0x0064
                    && segs[1] == 0xff9b
                    && segs[2] == 0
                    && segs[3] == 0
                    && segs[4] == 0
                    && segs[5] == 0)
                || (segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2] == 0x0001)
        }
    }
}

/// Parse and statically validate an outbound download URL before any network resolution.
pub fn validate_download_url_static(raw: &str) -> Result<reqwest::Url, String> {
    let parsed =
        reqwest::Url::parse(raw.trim()).map_err(|e| format!("URL tải tệp không hợp lệ: {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("Chỉ hỗ trợ URL http:// hoặc https://".into());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("URL tải tệp không được chứa thông tin đăng nhập (userinfo)".into());
    }
    let Some(host_raw) = parsed.host_str() else {
        return Err("URL tải tệp thiếu tên máy chủ".into());
    };
    let host_clean = host_raw
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host_clean.is_empty() {
        return Err("URL tải tệp thiếu tên máy chủ hợp lệ".into());
    }
    if host_clean == "localhost"
        || host_clean.ends_with(".localhost")
        || host_clean.ends_with(".local")
        || host_clean.ends_with(".internal")
        || host_clean.ends_with(".home.arpa")
    {
        return Err(format!(
            "Từ chối URL nội bộ (SSRF protection): {host_clean}"
        ));
    }
    if let Ok(ip) = host_clean.parse::<std::net::IpAddr>() {
        if is_forbidden_ssrf_ip(ip) {
            return Err(format!(
                "Từ chối địa chỉ IP nội bộ/đặc biệt (SSRF protection): {ip}"
            ));
        }
    }
    Ok(parsed)
}

/// Resolve an HTTP `Location` header relative to `current` and apply full SSRF static validation.
pub fn resolve_redirect_target(
    current: &reqwest::Url,
    location: &str,
) -> Result<reqwest::Url, String> {
    let loc = location.trim();
    if loc.is_empty() {
        return Err("Phản hồi chuyển hướng thiếu Location header".into());
    }
    let next = current
        .join(loc)
        .map_err(|e| format!("URL chuyển hướng không hợp lệ: {e}"))?;
    validate_download_url_static(next.as_str())
}

/// Download bytes by manually following up to five redirects, SSRF-validating every hop.
///
/// Residual risk: DNS answers are validated immediately before connecting, but the HTTP
/// client re-resolves the host name at connect time, so a rebinding attacker with a short
/// TTL can swap answers between validation and connection. IP pinning is not implemented;
/// this residual is accepted for untrusted URLs in unbound mode, while trusted Zalo CDN
/// hosts are mitigated by their trusted download path.
async fn download_bytes_ssrf_safe(
    session: &Session,
    initial_url: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    const MAX_REDIRECTS: usize = 5;
    let mut current = validate_download_url_static(initial_url)?;

    for hop in 0..=MAX_REDIRECTS {
        let host_clean = current
            .host_str()
            .unwrap_or("")
            .trim()
            .trim_start_matches('[')
            .trim_end_matches(']')
            .trim_end_matches('.')
            .to_string();
        let port = current.port_or_known_default().unwrap_or(80);
        if host_clean.parse::<std::net::IpAddr>().is_err() {
            let addrs: Vec<std::net::SocketAddr> = match tokio::time::timeout(
                std::time::Duration::from_secs(15),
                tokio::net::lookup_host((host_clean.as_str(), port)),
            )
            .await
            {
                Ok(Ok(iter)) => iter.collect(),
                Ok(Err(e)) => {
                    return Err(format!(
                        "Không phân giải được tên miền tải tệp ({host_clean}): {e}"
                    ));
                }
                Err(_) => {
                    return Err(format!("Quá thời gian phân giải DNS cho '{host_clean}'"));
                }
            };
            if addrs.is_empty() {
                return Err(format!("Không tìm thấy địa chỉ IP nào cho '{host_clean}'"));
            }
            for addr in &addrs {
                if is_forbidden_ssrf_ip(addr.ip()) {
                    return Err(format!(
                        "Từ chối tải tệp vì '{host_clean}' phân giải tới IP nội bộ/đặc biệt: {}",
                        addr.ip()
                    ));
                }
            }
        }

        let resp = if crate::endpoints::is_trusted_zalo_download_url(current.as_str()) {
            session
                .build_trusted_download_request(
                    current.as_str(),
                    std::time::Duration::from_secs(60),
                )
                .map_err(|e| format!("Không tạo được yêu cầu tải tệp: {e}"))?
                .send()
                .await
                .map_err(|e| format!("Không thể tải tệp: {e}"))?
        } else {
            let client = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(std::time::Duration::from_secs(60))
                .build()
                .map_err(|e| format!("Không tạo được HTTP client an toàn: {e}"))?;
            client
                .get(current.as_str())
                .send()
                .await
                .map_err(|e| format!("Không thể tải tệp: {e}"))?
        };

        if resp.status().is_redirection() {
            if hop >= MAX_REDIRECTS {
                return Err(format!(
                    "Quá số lần chuyển hướng tối đa ({MAX_REDIRECTS}) khi tải tệp"
                ));
            }
            let Some(loc_val) = resp.headers().get(reqwest::header::LOCATION) else {
                return Err("Phản hồi chuyển hướng thiếu Location header".into());
            };
            let loc_str = loc_val
                .to_str()
                .map_err(|_| "Location header chứa ký tự không hợp lệ".to_string())?;
            current = resolve_redirect_target(&current, loc_str)?;
            continue;
        }

        return crate::media_resources::read_bounded_response(resp, max_bytes)
            .await
            .map_err(|e| format!("Tải tệp thất bại: {e}"));
    }

    Err(format!(
        "Quá số lần chuyển hướng tối đa ({MAX_REDIRECTS}) khi tải tệp"
    ))
}

fn infer_mime_type(filename: &str, bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("image/jpeg");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    let ext = Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssrf_rejects_internal_targets() {
        for raw in [
            "http://127.0.0.1/x",
            "http://10.1.2.3/x",
            "http://192.168.0.1/x",
            "http://[::1]/x",
            "http://169.254.169.254/latest",
            "http://localhost/x",
            "http://100.64.0.1/x",
        ] {
            assert!(validate_download_url_static(raw).is_err(), "{raw}");
        }
        assert!(validate_download_url_static("https://example.com/file.png").is_ok());
    }

    #[test]
    fn ssrf_rejects_userinfo_and_non_http() {
        assert!(validate_download_url_static("file:///etc/passwd").is_err());
        assert!(validate_download_url_static("https://user:pass@example.com/x").is_err());
    }

    #[test]
    fn redirect_target_is_revalidated() {
        let base = reqwest::Url::parse("https://example.com/a").unwrap();
        assert!(resolve_redirect_target(&base, "http://127.0.0.1/b").is_err());
        assert!(resolve_redirect_target(&base, "/c").is_ok());
    }

    #[test]
    fn forbidden_ip_ranges() {
        assert!(is_forbidden_ssrf_ip("127.0.0.1".parse().unwrap()));
        assert!(is_forbidden_ssrf_ip("100.64.0.1".parse().unwrap()));
        assert!(is_forbidden_ssrf_ip("fd00::1".parse().unwrap()));
        assert!(!is_forbidden_ssrf_ip("8.8.8.8".parse().unwrap()));
    }
}
