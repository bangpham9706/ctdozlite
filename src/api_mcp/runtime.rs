//! Headless MCP runtime: session snapshots, profile-checked history access, event publication,
//! and owner-process call workflows bridged onto [`crate::call::CallBridge`].
//!
//! The runtime is constructed only by the process that owns the live Zalo session: a standalone
//! `--mcp`/`--api-only` owner, or the embedded server inside the GUI/worker owner. A remote GUI
//! viewer never serves MCP and never holds a [`CallBridge`], so call tools here answer with a
//! Vietnamese unavailable error instead of fabricating success.
//!
//! Every event is published after the relevant snapshot is taken and never while the Zalo
//! session lock is held. Frame payloads and credentials are never logged or put on the bus.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use anyhow::Result;
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{watch, Mutex};

use crate::call::CallBridge;
use crate::chat::{self, Thread};
use crate::scheduler;
use crate::session::Session;
use crate::store::{self, MessageStore};

use super::config::{is_group_thread_alias, normalize_thread_key, McpConfig};
use super::events::{McpEvent, McpEventBus};

/// Default auto-reply configuration filename inside the active data directory.
pub const AUTOREPLY_FILE: &str = "autoreply_rules.json";
/// Default local HTTP API & MCP server port.
pub const DEFAULT_API_PORT: u16 = 17890;
/// Canonical error message returned when a configured SQLite profile belongs to another account.
pub const PROFILE_ACCESS_ERROR: &str = "Hồ sơ dữ liệu thuộc tài khoản khác hoặc chưa đăng nhập";
/// JSON-RPC error code returned when a configured SQLite profile fails ownership checks.
pub const PROFILE_ACCESS_RPC_CODE: i64 = -32000;
/// Error returned by headless call tools when the owner process has no call engine handle.
pub const CALL_BRIDGE_UNAVAILABLE: &str = "Không khả dụng: tiến trình MCP này không có CallBridge. Hãy chạy MCP trong tiến trình GUI đang sở hữu phiên Zalo; chế độ --mcp độc lập không điều khiển được cuộc gọi.";

/// Error marker returned by [`McpRuntime::with_history_for_ctx`] when `profile_owner` rejects access.
#[derive(Debug)]
pub struct ProfileAccessDenied;

impl std::fmt::Display for ProfileAccessDenied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(PROFILE_ACCESS_ERROR)
    }
}

impl std::error::Error for ProfileAccessDenied {}

/// Return `true` when an [`anyhow::Error`] carries [`ProfileAccessDenied`].
pub fn is_profile_access_denied_err(err: &anyhow::Error) -> bool {
    err.is::<ProfileAccessDenied>()
}

/// Access mode controlling schema migration and SQLite lock acquisition inside
/// [`McpRuntime::with_history_for_ctx`].
#[derive(Clone, Copy)]
pub enum HistoryAccess {
    ReadMessages,
    ReadScheduled,
    WriteMessages,
    WriteScheduled,
}

fn check_configured_history_owner(conn: &rusqlite::Connection, uin: &str) -> Result<()> {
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

/// Resolve the SQLite path for an active UIN, respecting an explicit non-empty `configured_db`
/// and optionally falling back to the empty-account DB when `allow_empty_fallback` is `true`.
pub fn resolve_db_for_uin_with_fallback(
    uin: &str,
    configured_db: &str,
    allow_empty_fallback: bool,
) -> Option<String> {
    if !configured_db.is_empty() {
        Some(configured_db.to_string())
    } else if !uin.is_empty() {
        Some(store::db_path_for_account(uin))
    } else if allow_empty_fallback {
        Some(store::db_path_for_account(""))
    } else {
        None
    }
}

/// Resolve the SQLite path for an active UIN, respecting an explicit non-empty `configured_db`.
pub fn resolve_db_for_uin(uin: &str, configured_db: &str) -> Option<String> {
    resolve_db_for_uin_with_fallback(uin, configured_db, false)
}

/// Injectable async downloader hook used by tests to stub HTTP attachment fetches without sockets.
pub type DownloadHook = Arc<
    dyn Fn(
            String,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = std::result::Result<Vec<u8>, String>> + Send>,
        > + Send
        + Sync,
>;

/// Load account-scoped cached threads and merge SQLite message history on an opened [`MessageStore`].
pub fn load_account_threads_on_store(
    uin: &str,
    store: &MessageStore,
    max_msgs: usize,
) -> Vec<Thread> {
    let mut threads = if !uin.is_empty() {
        chat::load_threads_cache_for(uin)
    } else {
        chat::load_threads_cache()
    };
    let _ = store.hydrate_threads(&mut threads, max_msgs);
    threads
}

/// Load account-scoped cached threads and merge SQLite message history.
pub fn load_account_threads(uin: &str, db_path: &str, max_msgs: usize) -> Vec<Thread> {
    let mut threads = if !uin.is_empty() {
        chat::load_threads_cache_for(uin)
    } else {
        chat::load_threads_cache()
    };
    store::load_history_into_threads(db_path, &mut threads, max_msgs);
    threads
}

/// Keyword-triggered automatic reply rule stored in `autoreply_rules.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AutoReplyRule {
    pub id: String,
    pub keyword: String,
    /// `"contains"` (default), `"exact"`, or `"prefix"`.
    #[serde(default = "default_match_mode")]
    pub match_mode: String,
    pub reply_text: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Optional filter: `"all"`, `"direct"`, or `"group"`.
    #[serde(default = "default_scope")]
    pub scope: String,
}

fn default_match_mode() -> String {
    "contains".into()
}

fn default_true() -> bool {
    true
}

fn default_scope() -> String {
    "all".into()
}

/// Validate auto-reply rule fields (`keyword`, `reply_text`, `match_mode`, and `scope`).
///
/// # Errors
/// Returns a descriptive Vietnamese validation message when any field is invalid.
pub fn validate_autoreply_rule(rule: &AutoReplyRule) -> std::result::Result<(), String> {
    if rule.keyword.trim().is_empty() || rule.reply_text.trim().is_empty() {
        return Err("Cần cung cấp cả keyword và reply_text khác rỗng".into());
    }
    if !matches!(rule.match_mode.as_str(), "contains" | "exact" | "prefix") {
        return Err(format!("match_mode không hợp lệ: '{}'", rule.match_mode));
    }
    if !matches!(rule.scope.as_str(), "all" | "direct" | "group") {
        return Err(format!("scope không hợp lệ: '{}'", rule.scope));
    }
    Ok(())
}

/// Load saved auto-reply rules (best-effort for GUI callers).
pub fn load_autoreply_rules() -> Vec<AutoReplyRule> {
    std::fs::read_to_string(AUTOREPLY_FILE)
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<AutoReplyRule>>(&s).ok())
        .unwrap_or_default()
}

/// Atomically persist auto-reply rules with private permissions.
///
/// # Errors
/// Returns an error if serialization or atomic file replacement fails.
pub fn save_autoreply_rules(rules: &[AutoReplyRule]) -> Result<()> {
    let text = serde_json::to_string_pretty(rules)?;
    crate::data_dir::write_private_atomic(std::path::Path::new(AUTOREPLY_FILE), text.as_bytes())?;
    Ok(())
}

/// Match an incoming message against active auto-reply rules.
pub fn match_autoreply_rule(
    rules: &[AutoReplyRule],
    incoming_text: &str,
    is_group: bool,
) -> Option<AutoReplyRule> {
    let msg_lower = incoming_text.trim().to_lowercase();
    if msg_lower.is_empty() {
        return None;
    }
    for rule in rules {
        if !rule.enabled {
            continue;
        }
        let kw = rule.keyword.trim().to_lowercase();
        if kw.is_empty() || rule.reply_text.trim().is_empty() {
            continue;
        }
        match rule.scope.as_str() {
            "direct" if is_group => continue,
            "group" if !is_group => continue,
            _ => {}
        }
        let matched = match rule.match_mode.as_str() {
            "exact" => msg_lower == kw,
            "prefix" => msg_lower.starts_with(&kw),
            _ => msg_lower.contains(&kw),
        };
        if matched {
            return Some(rule.clone());
        }
    }
    None
}

/// Point-in-time session snapshot tying `session`, `uin`, `db_path`, and generation counter together.
#[derive(Clone)]
pub struct SessionContext {
    pub gen: u64,
    pub session: Session,
    pub uin: String,
    pub db_path: Option<String>,
}

/// Outcome of one [`McpRuntime::poll_sync_once`] cycle.
pub struct PollSyncOutcome {
    pub inserted: Vec<(String, String, bool, crate::store::StoredMessage)>,
    pub thread_count: usize,
    pub fetched_remote: bool,
    pub is_baseline: bool,
}

/// Shared headless runtime powering MCP/REST request execution, live events, and call tools.
pub struct McpRuntime {
    pub session: Arc<Mutex<Session>>,
    pub db_path: String,
    pub config: Arc<McpConfig>,
    pub events: Arc<McpEventBus>,
    pub pending_qr: Arc<Mutex<Option<crate::qr::QrLogin>>>,
    pub download_hook: RwLock<Option<DownloadHook>>,
    call_bridge: RwLock<Option<Arc<CallBridge>>>,
    session_gen: AtomicU64,
    shutdown_tx: watch::Sender<bool>,
}

impl McpRuntime {
    /// Initialize a headless [`McpRuntime`] for MCP/REST request execution and event delivery.
    pub fn new(session: Arc<Mutex<Session>>, db_path: String, config: McpConfig) -> Arc<Self> {
        let (shutdown_tx, _) = watch::channel(false);
        Arc::new(Self {
            session,
            db_path,
            config: Arc::new(config),
            events: Arc::new(McpEventBus::new()),
            pending_qr: Arc::new(Mutex::new(None)),
            download_hook: RwLock::new(None),
            call_bridge: RwLock::new(None),
            session_gen: AtomicU64::new(1),
            shutdown_tx,
        })
    }

    /// Return `true` after [`Self::shutdown`] has signaled runtime shutdown.
    pub fn is_shutdown(&self) -> bool {
        *self.shutdown_tx.borrow()
    }

    /// Signal all background loops to stop cleanly.
    pub fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    /// Subscribe to runtime shutdown notifications.
    pub fn subscribe_shutdown(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    /// MCP-STUB: background WebSocket/polling/scheduler workers need base APIs that do not
    /// exist yet. blocked_on: `chat::poll_new_messages_fetch_remote`,
    /// `store::persist_threads_returning_new_preserving_local`, `store::hydrate_threads_normalized`,
    /// `store::InferredThreadType` + `MessageStore::infer_unambiguous_thread_type`,
    /// `scheduler::init_scheduler_schema_in_tx`, `scheduler::claim_next_due_scheduled_message_scoped_typed`,
    /// `scheduler::recover_stale_sending_messages_for_owner_typed`,
    /// `scheduler::release_claimed_scheduled_message`,
    /// `scheduler::mark_scheduled_failed_for_owner`, `scheduler::mark_scheduled_sent_for_owner`,
    /// `scheduler::mark_scheduled_delivered_unreconciled`,
    /// `scheduler::cleanup_delivered_pending_delete`, `scheduler::FOREIGN_STALE_CLAIM_SECS`,
    /// `scheduler::SCHEDULED_SEND_TIMEOUT_SECS`, `store::extract_attachment_info`.
    /// The server still answers every on-demand tool call; only live push is unavailable.
    pub fn start_background_workers(self: &Arc<Self>) {
        eprintln!(
            "⚠️ Đồng bộ nền MCP chưa khả dụng trên bản này: máy chủ vẫn trả lời các lệnh gọi công cụ trực tiếp."
        );
    }

    /// MCP-STUB: one polling cycle needs the missing base APIs listed on
    /// [`McpRuntime::start_background_workers`]. blocked_on: same list.
    ///
    /// # Errors
    /// Always returns a Vietnamese unavailable error on this tree.
    pub async fn poll_sync_once(
        self: &Arc<Self>,
        _is_baseline: bool,
    ) -> Result<(SessionContext, PollSyncOutcome)> {
        anyhow::bail!("Chưa hỗ trợ đồng bộ tin nhắn nền trong tiến trình MCP này")
    }

    /// Return the current monotonic session generation counter.
    pub fn current_session_gen(&self) -> u64 {
        self.session_gen.load(Ordering::SeqCst)
    }

    /// Atomically snapshot the active session, UIN, resolved SQLite path, and session generation.
    pub async fn snapshot_session_context(&self) -> SessionContext {
        let s = self.session.lock().await;
        let gen = self.session_gen.load(Ordering::SeqCst);
        let uin = s.login.as_ref().map(|l| l.uin.clone()).unwrap_or_default();
        let db_path = resolve_db_for_uin_with_fallback(
            &uin,
            &self.db_path,
            self.config.allow_empty_account_db_fallback,
        );
        SessionContext {
            gen,
            session: s.clone(),
            uin,
            db_path,
        }
    }

    /// Resolve the active session's UIN and effective SQLite database path dynamically.
    pub async fn resolve_session_context(&self) -> (String, Option<String>) {
        let ctx = self.snapshot_session_context().await;
        (ctx.uin, ctx.db_path)
    }

    /// Atomically install a new logged-in or switched session and reset generation-scoped state.
    pub async fn replace_session(&self, new_session: Session) {
        {
            let mut s = self.session.lock().await;
            *s = new_session;
            self.session_gen.fetch_add(1, Ordering::SeqCst);
        }
        *self.pending_qr.lock().await = None;
        self.events.clear_buffer();
    }

    /// Run a blocking SQLite operation against `ctx`'s database using profile-ownership
    /// verification and explicit [`HistoryAccess`] locking/schema discipline.
    ///
    /// # Errors
    /// Returns [`ProfileAccessDenied`] when `profile_owner` denies access, or any underlying SQLite/task error.
    pub async fn with_history_for_ctx<T: Send + 'static>(
        &self,
        ctx: &SessionContext,
        access: HistoryAccess,
        operation: impl FnOnce(&mut MessageStore, &str) -> Result<T> + Send + 'static,
    ) -> Result<Option<T>> {
        let Some(path) = ctx.db_path.clone() else {
            return Ok(None);
        };
        let configured = !self.db_path.is_empty();
        let uin = ctx.uin.clone();
        tokio::task::spawn_blocking(move || {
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

    /// Return `true` when App Lock currently blocks MCP/REST access.
    pub fn is_app_locked(&self) -> bool {
        self.config.is_app_locked()
    }

    /// Reject requests when App Lock is enabled or unreadable.
    ///
    /// # Errors
    /// Returns an `app_locked:` error when PIN lock protection is active.
    pub fn check_app_unlocked(&self) -> std::result::Result<(), String> {
        self.config.check_app_unlocked()
    }

    /// Resolve the direct-vs-group identity of `--thread` from the local threads table.
    ///
    /// # Errors
    /// Returns `wrong_thread:` when the bare ID exists as both a direct and a group thread.
    pub async fn resolve_bound_thread_is_group_for_ctx(
        &self,
        ctx: &SessionContext,
    ) -> std::result::Result<Option<bool>, String> {
        let Some(ref bound) = self.config.bound_thread else {
            return Ok(None);
        };
        if is_group_thread_alias(bound) {
            return Ok(Some(true));
        }
        if ctx.db_path.is_none() {
            return Ok(Some(false));
        }
        let bound_owned = bound.clone();
        let normalized = normalize_thread_key(bound);
        let group_alias = format!("group_{normalized}");
        let rows = self
            .with_history_for_ctx(ctx, HistoryAccess::ReadMessages, move |store, _| {
                let mut stmt = store.conn.prepare(
                    "SELECT DISTINCT is_group FROM threads WHERE thread_id IN (?1, ?2, ?3)",
                )?;
                let flags = stmt
                    .query_map(
                        [
                            bound_owned.as_str(),
                            normalized.as_str(),
                            group_alias.as_str(),
                        ],
                        |row| row.get::<_, i64>(0),
                    )?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(flags)
            })
            .await
            .map_err(|e| {
                if is_profile_access_denied_err(&e) {
                    PROFILE_ACCESS_ERROR.to_string()
                } else {
                    format!("Không thể xác định loại hội thoại ràng buộc: {e}")
                }
            })?
            .unwrap_or_default();
        let has_direct = rows.iter().any(|flag| *flag == 0);
        let has_group = rows.iter().any(|flag| *flag != 0);
        match (has_direct, has_group) {
            (true, true) => Err(format!(
                "wrong_thread: Ràng buộc --thread '{bound}' không xác định rõ cá nhân hay nhóm (tồn tại cả hai loại trong SQLite); hãy chỉ định rõ 'group_{}' cho nhóm.",
                normalize_thread_key(bound)
            )),
            (_, true) => Ok(Some(true)),
            _ => Ok(Some(false)),
        }
    }

    /// Resolve the direct-vs-group identity of `--thread` for the current session generation.
    ///
    /// # Errors
    /// Returns `wrong_thread:` when the bound bare ID is ambiguous across direct and group rows.
    pub async fn resolve_bound_thread_is_group(&self) -> std::result::Result<Option<bool>, String> {
        if self.config.bound_thread.is_none() {
            return Ok(None);
        }
        let ctx = self.snapshot_session_context().await;
        self.resolve_bound_thread_is_group_for_ctx(&ctx).await
    }

    /// Return `true` when `ev` is permitted under current App Lock and typed thread scope.
    pub fn is_event_permitted(&self, ev: &McpEvent, bound_is_group_hint: Option<bool>) -> bool {
        if self.is_app_locked() {
            return false;
        }
        if let Some(ref tid) = ev.thread_id {
            if !self.config.is_thread_allowed(tid) {
                return false;
            }
            if self.config.bound_thread.is_some() {
                let ev_is_group = ev.is_group.unwrap_or_else(|| is_group_thread_alias(tid));
                if !self
                    .config
                    .is_thread_allowed_typed(tid, ev_is_group, bound_is_group_hint)
                {
                    return false;
                }
            }
            return true;
        }
        !(self.config.bound_thread.is_some()
            && matches!(
                ev.kind.as_str(),
                "autoreply_updated" | "account_switched" | "session_logged_in"
            ))
    }

    /// Install or clear a test download hook used instead of live HTTP sockets.
    pub fn set_download_hook(&self, hook: Option<DownloadHook>) {
        if let Ok(mut guard) = self.download_hook.write() {
            *guard = hook;
        }
    }

    /// Publish a live event without holding the Zalo session lock.
    ///
    /// Callers must snapshot any session state first, drop the guard, and only then publish.
    pub fn publish_event(&self, kind: &str, thread_id: Option<String>, data: Value) -> McpEvent {
        self.events.publish(kind, thread_id, data)
    }

    /// Inject the owner process's call engine handle. Only the process owning the live
    /// [`Session`] and its GUI call engine may call this; remote viewers have no bridge.
    pub fn set_call_bridge(&self, bridge: Arc<CallBridge>) {
        if let Ok(mut guard) = self.call_bridge.write() {
            *guard = Some(bridge);
        }
    }

    /// Drop the injected call engine handle (for example when the GUI call engine stops).
    pub fn clear_call_bridge(&self) {
        if let Ok(mut guard) = self.call_bridge.write() {
            *guard = None;
        }
    }

    /// Return `true` when this owner process has an injected call engine handle.
    pub fn has_call_bridge(&self) -> bool {
        self.call_bridge().is_some()
    }

    /// Clone the injected call engine handle, if any.
    pub fn call_bridge(&self) -> Option<Arc<CallBridge>> {
        self.call_bridge
            .read()
            .ok()
            .and_then(|guard| guard.as_ref().map(Arc::clone))
    }

    fn call_write_denied(&self, tool: &str) -> Option<(u16, Value)> {
        if self.config.read_only {
            return Some((
                400,
                json!({
                    "error": format!("Chế độ chỉ đọc (--mcp-read-only) đang bật: từ chối thao tác '{tool}'")
                }),
            ));
        }
        None
    }

    fn call_thread_denied(&self, tool: &str, target: Option<&str>) -> Option<(u16, Value)> {
        let want = self.config.bound_thread.as_ref()?;
        let got = target.map(str::trim).filter(|s| !s.is_empty());
        let matches = got.is_some_and(|got| {
            got == want.trim() || normalize_thread_key(got) == normalize_thread_key(want)
        });
        if matches {
            return None;
        }
        Some((
            400,
            json!({
                "error": format!("wrong_thread: công cụ '{tool}' bị khóa vào hội thoại '{want}'")
            }),
        ))
    }

    fn call_bridge_unavailable(&self) -> (u16, Value) {
        (503, json!({ "error": CALL_BRIDGE_UNAVAILABLE }))
    }

    fn call_make(&self, args: &Value) -> (u16, Value) {
        if let Some(reject) = self.call_write_denied("zalo_call_make") {
            return reject;
        }
        let Some(partner_id) = args
            .get("partner_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return (
                400,
                json!({ "error": "Thiếu tham số bắt buộc: partner_id" }),
            );
        };
        if let Some(reject) = self.call_thread_denied("zalo_call_make", Some(partner_id)) {
            return reject;
        }
        let partner_name = args
            .get("partner_name")
            .and_then(Value::as_str)
            .unwrap_or(partner_id);
        let is_video = args
            .get("is_video")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_group = args
            .get("is_group")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let Some(bridge) = self.call_bridge() else {
            return self.call_bridge_unavailable();
        };
        bridge.make_call(partner_id, partner_name, None, is_video, is_group);
        self.publish_event(
            "call_updated",
            Some(partner_id.to_string()),
            json!({
                "action": "make",
                "queued": true,
                "is_video": is_video,
                "is_group": is_group,
            }),
        );
        (
            200,
            json!({
                "ok": true,
                "queued": true,
                "action": "make_call",
                "partner_id": partner_id,
                "is_video": is_video,
                "is_group": is_group,
            }),
        )
    }

    fn call_answer(&self, args: &Value) -> (u16, Value) {
        if let Some(reject) = self.call_write_denied("zalo_call_answer") {
            return reject;
        }
        let accept = args.get("accept").and_then(Value::as_bool).unwrap_or(true);
        let cam_start_off = args
            .get("cam_start_off")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let Some(bridge) = self.call_bridge() else {
            return self.call_bridge_unavailable();
        };
        bridge.answer_call(accept, cam_start_off);
        self.publish_event(
            "call_updated",
            None,
            json!({
                "action": if accept { "answer" } else { "decline" },
                "queued": true,
                "cam_start_off": cam_start_off,
            }),
        );
        (
            200,
            json!({
                "ok": true,
                "queued": true,
                "action": if accept { "answer_call" } else { "decline_call" },
                "cam_start_off": cam_start_off,
            }),
        )
    }

    fn call_media(&self, args: &Value) -> (u16, Value) {
        if let Some(reject) = self.call_write_denied("zalo_call_media") {
            return reject;
        }
        let Some(mic_on) = args.get("mic_on").and_then(Value::as_bool) else {
            return (
                400,
                json!({ "error": "Thiếu tham số bắt buộc: mic_on (boolean)" }),
            );
        };
        let Some(cam_on) = args.get("cam_on").and_then(Value::as_bool) else {
            return (
                400,
                json!({ "error": "Thiếu tham số bắt buộc: cam_on (boolean)" }),
            );
        };
        let Some(bridge) = self.call_bridge() else {
            return self.call_bridge_unavailable();
        };
        bridge.set_media_state(mic_on, cam_on);
        self.publish_event(
            "call_updated",
            None,
            json!({ "action": "media", "queued": true, "mic_on": mic_on, "cam_on": cam_on }),
        );
        (
            200,
            json!({
                "ok": true,
                "queued": true,
                "action": "set_media_state",
                "mic_on": mic_on,
                "cam_on": cam_on,
            }),
        )
    }

    fn call_invite(&self, args: &Value) -> (u16, Value) {
        if let Some(reject) = self.call_write_denied("zalo_call_invite") {
            return reject;
        }
        let user_ids: Vec<String> = args
            .get("user_ids")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if user_ids.is_empty() {
            return (
                400,
                json!({ "error": "Thiếu tham số bắt buộc: user_ids (mảng ID người dùng)" }),
            );
        }
        let Some(bridge) = self.call_bridge() else {
            return self.call_bridge_unavailable();
        };
        let count = user_ids.len();
        bridge.invite_group_members(user_ids);
        self.publish_event(
            "call_updated",
            None,
            json!({ "action": "invite", "queued": true, "invited_count": count }),
        );
        (
            200,
            json!({
                "ok": true,
                "queued": true,
                "action": "invite_group_members",
                "invited_count": count,
            }),
        )
    }

    fn call_end(&self, _args: &Value) -> (u16, Value) {
        if let Some(reject) = self.call_write_denied("zalo_call_end") {
            return reject;
        }
        let Some(bridge) = self.call_bridge() else {
            return self.call_bridge_unavailable();
        };
        bridge.end_call();
        self.publish_event(
            "call_updated",
            None,
            json!({ "action": "end", "queued": true }),
        );
        (
            200,
            json!({ "ok": true, "queued": true, "action": "end_call" }),
        )
    }

    /// MCP-STUB: audio playback/recording for calls needs a CallBridge audio API that the
    /// headless base does not expose. blocked_on: `call.rs` `CallBridge` (e.g.
    /// `set_audio_playback(&self, path: &Path)` and `start_call_recording(&self, dir: &Path)`).
    fn call_audio(&self, _args: &Value) -> (u16, Value) {
        (
            400,
            json!({
                "error": "Chưa hỗ trợ: điều khiển phát/thu âm thanh cuộc gọi qua MCP chưa có API CallBridge tương ứng"
            }),
        )
    }

    /// MCP-STUB: virtual camera/microphone sources need a CallBridge media-source API that the
    /// headless base does not expose. blocked_on: `call.rs` `CallBridge` (e.g.
    /// `set_virtual_media(&self, source: VirtualMediaSource)`).
    fn call_virtual_media(&self, _args: &Value) -> (u16, Value) {
        (
            400,
            json!({
                "error": "Chưa hỗ trợ: nguồn camera/micro ảo qua MCP chưa có API CallBridge tương ứng"
            }),
        )
    }

    /// Dispatch one call tool by name, returning `None` for tools outside this slice.
    ///
    /// Mutating tools honor read-only mode; `zalo_call_make` also honors `--thread` binding.
    /// A process without an injected [`CallBridge`] answers with a Vietnamese unavailable error.
    pub async fn execute_call_tool(&self, name: &str, args: &Value) -> Option<(u16, Value)> {
        let out = match name {
            "zalo_call_make" => self.call_make(args),
            "zalo_call_answer" => self.call_answer(args),
            "zalo_call_media" => self.call_media(args),
            "zalo_call_invite" => self.call_invite(args),
            "zalo_call_end" => self.call_end(args),
            "zalo_call_audio" => self.call_audio(args),
            "zalo_call_virtual_media" => self.call_virtual_media(args),
            _ => return None,
        };
        Some(out)
    }
}

/// Return `true` when `name` belongs to the call tool family owned by this slice.
pub fn is_call_tool(name: &str) -> bool {
    matches!(
        name,
        "zalo_call_make"
            | "zalo_call_answer"
            | "zalo_call_media"
            | "zalo_call_invite"
            | "zalo_call_end"
            | "zalo_call_audio"
            | "zalo_call_virtual_media"
    )
}

/// Tool definitions for the call family, to be appended to `tools/list`.
pub fn call_tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "zalo_call_make",
            "description": "Bắt đầu cuộc gọi thoại/video Zalo tới một người hoặc nhóm (cần tiến trình GUI đang sở hữu phiên)",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "partner_id": { "type": "string", "description": "ID người nhận hoặc nhóm" },
                    "partner_name": { "type": "string", "description": "Tên hiển thị (mặc định dùng partner_id)" },
                    "is_video": { "type": "boolean", "description": "true để gọi video" },
                    "is_group": { "type": "boolean", "description": "true nếu gọi nhóm" }
                },
                "required": ["partner_id"]
            }
        }),
        json!({
            "name": "zalo_call_answer",
            "description": "Chấp nhận hoặc từ chối cuộc gọi đến",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "accept": { "type": "boolean", "description": "true để nghe, false để từ chối (mặc định true)" },
                    "cam_start_off": { "type": "boolean", "description": "true để bật camera ở trạng thái tắt khi nghe" }
                }
            }
        }),
        json!({
            "name": "zalo_call_media",
            "description": "Bật/tắt micro và camera trong cuộc gọi đang diễn ra",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "mic_on": { "type": "boolean", "description": "Bật micro" },
                    "cam_on": { "type": "boolean", "description": "Bật camera" }
                },
                "required": ["mic_on", "cam_on"]
            }
        }),
        json!({
            "name": "zalo_call_invite",
            "description": "Mời thêm thành viên vào cuộc gọi nhóm đang diễn ra",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "user_ids": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Danh sách ID người dùng cần mời"
                    }
                },
                "required": ["user_ids"]
            }
        }),
        json!({
            "name": "zalo_call_end",
            "description": "Kết thúc hoặc hủy cuộc gọi hiện tại",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "zalo_call_audio",
            "description": "Phát/thu âm thanh cuộc gọi (chưa hỗ trợ: thiếu API CallBridge âm thanh)",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["start_playback", "stop_playback", "start_recording", "stop_recording"],
                        "description": "Hành động âm thanh"
                    },
                    "path": { "type": "string", "description": "Đường dẫn tệp âm thanh (khi phát)" }
                },
                "required": ["action"]
            }
        }),
        json!({
            "name": "zalo_call_virtual_media",
            "description": "Nguồn camera/micro ảo cho cuộc gọi (chưa hỗ trợ: thiếu API CallBridge media ảo)",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "kind": { "type": "string", "enum": ["camera", "microphone"], "description": "Loại nguồn" },
                    "source": { "type": "string", "enum": ["file", "tone", "none"], "description": "Loại nguồn phát" },
                    "path": { "type": "string", "description": "Đường dẫn tệp nguồn (khi source=file)" }
                },
                "required": ["kind", "source"]
            }
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runtime_with(config: McpConfig) -> Arc<McpRuntime> {
        McpRuntime::new(
            Arc::new(Mutex::new(
                Session::new(false, false, false).expect("session"),
            )),
            String::new(),
            config,
        )
    }

    #[tokio::test]
    async fn call_tools_without_bridge_report_unavailable() {
        let runtime = runtime_with(McpConfig::default());
        let (status, payload) = runtime
            .execute_call_tool("zalo_call_make", &json!({ "partner_id": "u1" }))
            .await
            .expect("call tool");
        assert_eq!(status, 503);
        assert!(payload["error"]
            .as_str()
            .unwrap_or_default()
            .contains("CallBridge"));
    }

    #[tokio::test]
    async fn mutating_call_tools_honor_read_only_mode() {
        let runtime = runtime_with(McpConfig {
            read_only: true,
            ..McpConfig::default()
        });
        for tool in [
            "zalo_call_make",
            "zalo_call_answer",
            "zalo_call_media",
            "zalo_call_invite",
            "zalo_call_end",
        ] {
            let (status, payload) = runtime
                .execute_call_tool(tool, &json!({ "partner_id": "u1", "mic_on": true, "cam_on": false, "user_ids": ["u2"] }))
                .await
                .expect("call tool");
            assert_eq!(status, 400, "{tool}");
            assert!(
                payload["error"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("chỉ đọc"),
                "{tool}"
            );
        }
    }

    #[tokio::test]
    async fn make_call_honors_bound_thread() {
        let runtime = runtime_with(McpConfig {
            bound_thread: Some("group_1".into()),
            ..McpConfig::default()
        });
        let (status, payload) = runtime
            .execute_call_tool("zalo_call_make", &json!({ "partner_id": "2" }))
            .await
            .expect("call tool");
        assert_eq!(status, 400);
        assert!(payload["error"]
            .as_str()
            .unwrap_or_default()
            .starts_with("wrong_thread"));
        let (status, _) = runtime
            .execute_call_tool("zalo_call_make", &json!({ "partner_id": "g1" }))
            .await
            .expect("call tool");
        assert_eq!(status, 503);
    }

    #[tokio::test]
    async fn unknown_tool_is_not_owned_here() {
        let runtime = runtime_with(McpConfig::default());
        assert!(runtime
            .execute_call_tool("zalo_send_message", &json!({}))
            .await
            .is_none());
    }

    #[test]
    fn call_definitions_cover_every_owned_tool() {
        let names: Vec<String> = call_tool_definitions()
            .iter()
            .filter_map(|def| def.get("name").and_then(Value::as_str).map(str::to_string))
            .collect();
        for expected in [
            "zalo_call_make",
            "zalo_call_answer",
            "zalo_call_media",
            "zalo_call_invite",
            "zalo_call_end",
            "zalo_call_audio",
            "zalo_call_virtual_media",
        ] {
            assert!(names.iter().any(|name| name == expected), "{expected}");
            assert!(is_call_tool(expected));
        }
    }

    #[test]
    fn db_resolution_respects_configured_and_fallback() {
        assert_eq!(resolve_db_for_uin("", ""), None);
        assert_eq!(
            resolve_db_for_uin("u1", "/tmp/x.db").as_deref(),
            Some("/tmp/x.db")
        );
        assert!(resolve_db_for_uin_with_fallback("", "", true).is_some());
    }
}
