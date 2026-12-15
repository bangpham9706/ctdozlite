//! Headless MCP runtime: session snapshot/ownership, history access, auto-reply rules, and
//! the HTTP MCP session registry shared by the protocol and transport layers, plus the
//! owner-process call workflows bridged onto [`crate::call::CallBridge`].
//!
//! The runtime is constructed only by the process that owns the live Zalo session: a standalone
//! `--mcp`/`--api-only` owner, or the embedded server inside the GUI/worker owner. A remote GUI
//! viewer never serves MCP and never holds a [`CallBridge`], so call tools here answer with a
//! Vietnamese unavailable error instead of fabricating success.
//!
//! Every event is published after the relevant snapshot is taken and never while the Zalo
//! session lock is held. Frame payloads and credentials are never logged or put on the bus.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock};

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{watch, Mutex};

use crate::call::CallBridge;
use crate::chat;
use crate::scheduler;
use crate::session::Session;
use crate::store::{self, MessageStore};

use super::config::McpConfig;
use super::events::{McpEvent, McpEventBus};

/// Vietnamese error shown when a SQLite profile belongs to another account or nobody is logged in.
pub const PROFILE_ACCESS_ERROR: &str = "Hồ sơ dữ liệu thuộc tài khoản khác hoặc chưa đăng nhập";
/// JSON-RPC error code mapped to [`PROFILE_ACCESS_ERROR`] (HTTP 403 on the REST surface).
pub const PROFILE_ACCESS_RPC_CODE: i64 = -32000;
/// Error returned by headless call tools when the owner process has no call engine handle.
pub const CALL_BRIDGE_UNAVAILABLE: &str = "Không khả dụng: tiến trình MCP này không có CallBridge. Hãy chạy MCP trong tiến trình GUI đang sở hữu phiên Zalo; chế độ --mcp độc lập không điều khiển được cuộc gọi.";

#[derive(Debug)]
struct ProfileAccessDenied;

impl std::fmt::Display for ProfileAccessDenied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(PROFILE_ACCESS_ERROR)
    }
}

impl std::error::Error for ProfileAccessDenied {}

/// Return `true` when an [`anyhow::Error`] carries a profile-owner denial.
pub fn is_profile_access_denied_err(err: &anyhow::Error) -> bool {
    err.is::<ProfileAccessDenied>()
}

/// SQLite access mode controlling transaction locking and schema initialization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryAccess {
    /// Read messages and threads.
    ReadMessages,
    /// Read scheduled messages.
    ReadScheduled,
    /// Write messages, thread metadata, and privacy settings.
    WriteMessages,
    /// Write scheduled messages.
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
) -> Vec<chat::Thread> {
    let mut threads = if !uin.is_empty() {
        chat::load_threads_cache_for(uin)
    } else {
        chat::load_threads_cache()
    };
    let _ = store.hydrate_threads(&mut threads, max_msgs);
    threads
}

/// Load account-scoped cached threads and merge SQLite message history.
pub fn load_account_threads(uin: &str, db_path: &str, max_msgs: usize) -> Vec<chat::Thread> {
    let mut threads = if !uin.is_empty() {
        chat::load_threads_cache_for(uin)
    } else {
        chat::load_threads_cache()
    };
    store::load_history_into_threads(db_path, &mut threads, max_msgs);
    threads
}

/// Load threads for an account export, optionally skipping the on-disk thread cache.
pub fn load_account_threads_for_export_on_store(
    uin: &str,
    store: &MessageStore,
    max_msgs: usize,
    use_disk_thread_cache: bool,
) -> Vec<chat::Thread> {
    let mut threads = if !use_disk_thread_cache {
        Vec::new()
    } else if !uin.is_empty() {
        chat::load_threads_cache_for(uin)
    } else {
        chat::load_threads_cache()
    };
    let _ = store.hydrate_threads(&mut threads, max_msgs);
    threads
}

/// Load threads for an account export from an explicit database path.
pub fn load_account_threads_for_export(
    uin: &str,
    db_path: &str,
    max_msgs: usize,
    use_disk_thread_cache: bool,
) -> Vec<chat::Thread> {
    let mut threads = if !use_disk_thread_cache {
        Vec::new()
    } else if !uin.is_empty() {
        chat::load_threads_cache_for(uin)
    } else {
        chat::load_threads_cache()
    };
    store::load_history_into_threads(db_path, &mut threads, max_msgs);
    threads
}

/// Point-in-time session snapshot tying `session`, `uin`, `db_path`, and generation counter together.
#[derive(Clone)]
pub struct SessionContext {
    /// Monotonic session generation at snapshot time.
    pub gen: u64,
    /// Cloned Zalo session.
    pub session: Session,
    /// Active account UIN, empty when signed out.
    pub uin: String,
    /// Resolved SQLite path for this snapshot, if any.
    pub db_path: Option<String>,
}

const MAX_MCP_HTTP_SESSIONS: usize = 128;

#[derive(Default)]
struct McpSessionStore {
    sessions: HashMap<String, watch::Sender<bool>>,
    order: VecDeque<String>,
}

/// Keyword-triggered automatic reply rule stored in the auto-reply rules JSON file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AutoReplyRule {
    /// Stable rule identifier.
    pub id: String,
    /// Keyword to match.
    pub keyword: String,
    /// `"contains"` (default), `"exact"`, or `"prefix"`.
    #[serde(default = "default_match_mode")]
    pub match_mode: String,
    /// Reply text sent when the rule matches.
    pub reply_text: String,
    /// Whether the rule is active.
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

/// Legacy file name of the auto-reply rules JSON document.
pub const AUTOREPLY_FILE: &str = "autoreply_rules.json";
/// Default port of the local REST/MCP HTTP server.
pub const DEFAULT_API_PORT: u16 = 17890;

static AUTOREPLY_IO_LOCK: StdMutex<()> = StdMutex::new(());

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

/// Strictly load saved auto-reply rules from `path`, returning an empty vector only when the file
/// does not exist and propagating IO or JSON parse failures.
///
/// # Errors
/// Returns an error if reading fails (other than `NotFound`) or JSON parsing fails.
pub fn load_autoreply_rules_strict_from(path: &Path) -> Result<Vec<AutoReplyRule>> {
    match std::fs::read_to_string(path) {
        Ok(s) => Ok(serde_json::from_str::<Vec<AutoReplyRule>>(&s)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.into()),
    }
}

/// Resolve the on-disk auto-reply configuration path for an account `uin`,
/// storing authenticated accounts under `accounts/<uin>_autoreply_rules.json`
/// and falling back to [`AUTOREPLY_FILE`] when signed out or invalid.
pub fn autoreply_rules_path_for_account(uin: &str) -> PathBuf {
    let clean = uin.trim();
    let safe = !clean.is_empty()
        && clean
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if safe {
        crate::account_manager::accounts_dir().join(format!("{clean}_{AUTOREPLY_FILE}"))
    } else {
        PathBuf::from(AUTOREPLY_FILE)
    }
}

/// Strictly load saved auto-reply rules for the active account, returning an empty
/// vector only when the file does not exist and propagating IO or JSON parse failures.
///
/// # Errors
/// Returns an error if reading fails (other than `NotFound`) or JSON parsing fails.
pub fn load_autoreply_rules_strict() -> Result<Vec<AutoReplyRule>> {
    let uin = crate::account_manager::active_uin();
    let path = autoreply_rules_path_for_account(&uin);
    if !path.exists() && !uin.trim().is_empty() {
        let legacy = Path::new(AUTOREPLY_FILE);
        if legacy.exists() {
            return load_autoreply_rules_strict_from(legacy);
        }
    }
    load_autoreply_rules_strict_from(&path)
}

/// Load saved auto-reply rules for the active account (best-effort for GUI callers).
pub fn load_autoreply_rules() -> Vec<AutoReplyRule> {
    load_autoreply_rules_strict().unwrap_or_default()
}

/// Atomically persist auto-reply rules for the active account with private permissions.
///
/// # Errors
/// Returns an error if serialization or atomic file replacement fails.
pub fn save_autoreply_rules(rules: &[AutoReplyRule]) -> Result<()> {
    replace_autoreply_rules(rules)
}

/// Atomically load, mutate, and persist auto-reply rules at `path` under one serialization lock.
///
/// # Errors
/// Returns an error if strict loading, `f`, JSON serialization, or atomic write fails.
pub fn edit_autoreply_rules_at<F, T>(path: &Path, f: F) -> Result<T>
where
    F: FnOnce(&mut Vec<AutoReplyRule>) -> Result<T>,
{
    let _guard = AUTOREPLY_IO_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut rules = load_autoreply_rules_strict_from(path)?;
    let out = f(&mut rules)?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let text = serde_json::to_string_pretty(&rules)?;
    crate::data_dir::write_private_atomic(path, text.as_bytes())?;
    Ok(out)
}

/// Atomically load, mutate, and persist the active account's auto-reply rules under one serialization lock.
///
/// # Errors
/// Returns an error if strict loading, `f`, JSON serialization, or atomic write fails.
pub fn edit_autoreply_rules<F, T>(f: F) -> Result<T>
where
    F: FnOnce(&mut Vec<AutoReplyRule>) -> Result<T>,
{
    let uin = crate::account_manager::active_uin();
    edit_autoreply_rules_at(&autoreply_rules_path_for_account(&uin), f)
}

/// Atomically overwrite auto-reply rules at `path` under the auto-reply lock without parsing
/// existing disk contents, allowing corrupted files to be cleared or replaced cleanly.
///
/// # Errors
/// Returns an error if JSON serialization or atomic file replacement fails.
pub fn replace_autoreply_rules_at(path: &Path, rules: &[AutoReplyRule]) -> Result<()> {
    let _guard = AUTOREPLY_IO_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let text = serde_json::to_string_pretty(rules)?;
    crate::data_dir::write_private_atomic(path, text.as_bytes())?;
    Ok(())
}

/// Atomically overwrite the active account's auto-reply rules under the auto-reply lock without parsing
/// existing disk contents, allowing corrupted files to be cleared or replaced cleanly.
///
/// # Errors
/// Returns an error if JSON serialization or atomic file replacement fails.
pub fn replace_autoreply_rules(rules: &[AutoReplyRule]) -> Result<()> {
    let uin = crate::account_manager::active_uin();
    replace_autoreply_rules_at(&autoreply_rules_path_for_account(&uin), rules)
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
            "all" => {}
            "direct" if !is_group => {}
            "group" if is_group => {}
            _ => continue,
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

/// Outcome of one [`McpRuntime::poll_sync_once`] cycle.
pub struct PollSyncOutcome {
    pub inserted: Vec<(String, String, bool, crate::store::StoredMessage)>,
    pub thread_count: usize,
    pub fetched_remote: bool,
    pub is_baseline: bool,
}

/// Shared headless runtime powering the MCP server and local REST API.
pub struct McpRuntime {
    /// Live Zalo session.
    pub session: Arc<Mutex<Session>>,
    /// Explicitly configured SQLite path (empty means derive from the active UIN).
    pub db_path: String,
    /// Guardrail configuration.
    pub config: Arc<McpConfig>,
    /// Event bus feeding notifications, SSE, and resources.
    pub events: Arc<McpEventBus>,
    /// Pending QR login flow owned by the standalone MCP process, if any.
    pub pending_qr: Arc<Mutex<Option<crate::qr::QrLogin>>>,
    /// Subscribed resource URIs.
    pub subscriptions: Arc<StdMutex<HashSet<String>>>,
    /// Current MCP log level.
    pub log_level: Arc<StdMutex<String>>,
    download_hook: RwLock<Option<DownloadHook>>,
    call_bridge: RwLock<Option<Arc<CallBridge>>>,
    bound_thread_is_group: RwLock<Option<(u64, bool)>>,
    session_gen: AtomicU64,
    mcp_sessions: StdMutex<McpSessionStore>,
    workers_started: std::sync::atomic::AtomicBool,
    shutdown_tx: watch::Sender<bool>,
}

impl McpRuntime {
    /// Initialize a headless `McpRuntime` for MCP/REST request execution.
    pub fn new(
        session: Arc<Mutex<Session>>,
        db_path: String,
        config: McpConfig,
    ) -> Arc<Self> {
        let (shutdown_tx, _) = watch::channel(false);
        Arc::new(Self {
            session,
            db_path,
            config: Arc::new(config),
            events: Arc::new(McpEventBus::new()),
            pending_qr: Arc::new(Mutex::new(None)),
            subscriptions: Arc::new(StdMutex::new(HashSet::new())),
            log_level: Arc::new(StdMutex::new("info".to_string())),
            download_hook: RwLock::new(None),
            call_bridge: RwLock::new(None),
            bound_thread_is_group: RwLock::new(None),
            session_gen: AtomicU64::new(1),
            mcp_sessions: StdMutex::new(McpSessionStore::default()),
            workers_started: std::sync::atomic::AtomicBool::new(false),
            shutdown_tx,
        })
    }

    /// Return `true` after [`Self::shutdown`] has signaled runtime shutdown.
    pub fn is_shutdown(&self) -> bool {
        *self.shutdown_tx.borrow()
    }

    /// Signal runtime shutdown and close every registered HTTP MCP session.
    pub fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
        self.clear_mcp_sessions();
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
    pub fn start_background_workers(&self) {
        self.workers_started.store(true, Ordering::SeqCst);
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

    /// Return `true` once [`Self::start_background_workers`] was called.
    pub fn background_workers_started(&self) -> bool {
        self.workers_started.load(Ordering::SeqCst)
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
    /// Returns a profile-owner denial when `profile_owner` rejects access, or any underlying
    /// SQLite/task error.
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

    /// Resolve and latch the direct-vs-group identity of `--thread` using a caller-supplied
    /// [`SessionContext`] snapshot.
    ///
    /// # Errors
    /// Returns an error if SQLite lookup fails, `profile_owner` rejects access, or the bound bare
    /// ID is ambiguous across direct and group rows.
    pub async fn resolve_bound_thread_is_group_for_ctx(
        &self,
        ctx: &SessionContext,
    ) -> std::result::Result<Option<bool>, String> {
        let Some(ref bound) = self.config.bound_thread else {
            return Ok(None);
        };
        if super::config::is_group_thread_alias(bound) {
            return Ok(Some(true));
        }
        if let Ok(guard) = self.bound_thread_is_group.read() {
            if let Some((gen, latched)) = *guard {
                if gen == ctx.gen {
                    return Ok(Some(latched));
                }
            }
        }
        let resolved = if ctx.db_path.is_some() {
            let bound_owned = bound.clone();
            let found = self
                .with_history_for_ctx(ctx, HistoryAccess::ReadMessages, move |st, _| {
                    let want = super::config::normalize_thread_key(&bound_owned);
                    let mut has_direct = false;
                    let mut has_group = false;
                    for t in st.all_threads()? {
                        if t.thread_id == bound_owned
                            || super::config::normalize_thread_key(&t.thread_id) == want
                        {
                            if t.is_group {
                                has_group = true;
                            } else {
                                has_direct = true;
                            }
                        }
                    }
                    Ok((has_direct, has_group))
                })
                .await
                .map_err(|e| {
                    if is_profile_access_denied_err(&e) {
                        PROFILE_ACCESS_ERROR.to_string()
                    } else {
                        format!("Không thể xác định loại hội thoại ràng buộc: {e}")
                    }
                })?
                .unwrap_or((false, false));
            match found {
                (true, true) => {
                    return Err(format!(
                        "wrong_thread: Ràng buộc --thread '{bound}' không xác định rõ cá nhân hay nhóm (tồn tại cả hai loại trong SQLite); hãy chỉ định rõ 'group_{}' cho nhóm.",
                        super::config::normalize_thread_key(bound)
                    ));
                }
                (_, true) => true,
                _ => false,
            }
        } else {
            false
        };
        if let Ok(mut guard) = self.bound_thread_is_group.write() {
            if let Some((gen, existing)) = *guard {
                if gen == ctx.gen {
                    return Ok(Some(existing));
                }
            }
            if self.current_session_gen() == ctx.gen {
                *guard = Some((ctx.gen, resolved));
            }
        }
        Ok(Some(resolved))
    }

    /// Resolve and latch the direct-vs-group identity of `--thread` for the current session generation.
    ///
    /// # Errors
    /// Returns an error if SQLite lookup fails or the bound bare ID is ambiguous across direct and group rows.
    pub async fn resolve_bound_thread_is_group(&self) -> std::result::Result<Option<bool>, String> {
        let Some(ref bound) = self.config.bound_thread else {
            return Ok(None);
        };
        if super::config::is_group_thread_alias(bound) {
            return Ok(Some(true));
        }
        let ctx = self.snapshot_session_context().await;
        self.resolve_bound_thread_is_group_for_ctx(&ctx).await
    }

    /// Install or clear a test download hook used instead of live HTTP sockets.
    pub fn set_download_hook(&self, hook: Option<DownloadHook>) {
        if let Ok(mut guard) = self.download_hook.write() {
            *guard = hook;
        }
    }

    /// Clone the currently installed download hook, if any.
    pub fn download_hook(&self) -> Option<DownloadHook> {
        self.download_hook
            .read()
            .ok()
            .and_then(|guard| guard.as_ref().map(Arc::clone))
    }

    /// Return `true` when App Lock currently locks access.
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

    /// Return `true` when `ev` is permitted under current App Lock and typed thread scope.
    pub fn is_event_permitted(
        &self,
        ev: &McpEvent,
        bound_is_group_hint: Option<bool>,
    ) -> bool {
        if self.is_app_locked() {
            return false;
        }
        if let Some(ref tid) = ev.thread_id {
            if !self.config.is_thread_allowed(tid) {
                return false;
            }
            if self.config.bound_thread.is_some() {
                let ev_is_group = ev
                    .is_group
                    .unwrap_or_else(|| super::config::is_group_thread_alias(tid));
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

    /// Mint a new CSPRNG HTTP `Mcp-Session-Id` token, evicting the oldest session if full.
    ///
    /// # Errors
    /// Returns an error when the platform CSPRNG fails.
    pub fn create_mcp_session(&self) -> Result<String> {
        let mut raw = [0_u8; 24];
        getrandom::fill(&mut raw).map_err(|e| anyhow::anyhow!("CSPRNG error: {e}"))?;
        let sid: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        let mut evicted_tx = None;
        {
            let mut reg = self
                .mcp_sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            while reg.order.len() >= MAX_MCP_HTTP_SESSIONS {
                if let Some(old_id) = reg.order.pop_front() {
                    if let Some(tx) = reg.sessions.remove(&old_id) {
                        evicted_tx = Some(tx);
                        break;
                    }
                } else {
                    break;
                }
            }
            let (closed_tx, _) = watch::channel(false);
            reg.sessions.insert(sid.clone(), closed_tx);
            reg.order.push_back(sid.clone());
        }
        if let Some(tx) = evicted_tx {
            let _ = tx.send(true);
        }
        Ok(sid)
    }

    /// Return `true` when `session_id` is currently active in the HTTP session registry.
    pub fn is_mcp_session_active(&self, session_id: &str) -> bool {
        let reg = self
            .mcp_sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        reg.sessions.get(session_id).is_some_and(|tx| !*tx.borrow())
    }

    /// Subscribe to closure notifications for `session_id`, returning `None` if unknown/closed.
    pub fn subscribe_mcp_session_closed(&self, session_id: &str) -> Option<watch::Receiver<bool>> {
        let reg = self
            .mcp_sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        reg.sessions
            .get(session_id)
            .filter(|tx| !*tx.borrow())
            .map(watch::Sender::subscribe)
    }

    /// Terminate an active HTTP `Mcp-Session-Id` and notify any open SSE stream to close.
    pub fn terminate_mcp_session(&self, session_id: &str) -> bool {
        let removed = {
            let mut reg = self
                .mcp_sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            reg.order.retain(|id| id != session_id);
            reg.sessions.remove(session_id)
        };
        if let Some(tx) = removed {
            let _ = tx.send(true);
            true
        } else {
            false
        }
    }

    /// Close and clear all registered HTTP `Mcp-Session-Id` sessions.
    pub fn clear_mcp_sessions(&self) {
        let drained = {
            let mut reg = self
                .mcp_sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            reg.order.clear();
            std::mem::take(&mut reg.sessions)
        };
        for (_, tx) in drained {
            let _ = tx.send(true);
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

    /// Fail-closed scope denial for active-call tools whose target thread is unknown.
    ///
    /// blocked_on: `CallBridge::active_call_thread(&self) -> Option<(String, bool)>` — until the
    /// bridge can report the active call's thread, bound mode and allow-list mode deny these
    /// tools instead of guessing the active call belongs to the permitted scope.
    fn call_active_scope_denied(&self, tool: &str) -> Option<(u16, Value)> {
        if self.config.bound_thread.is_some() || self.config.allowed_threads.is_some() {
            return Some((
                400,
                json!({
                    "error": format!(
                        "Không thể xác định hội thoại của cuộc gọi đang hoạt động để kiểm tra phạm vi cho phép: từ chối thao tác '{tool}' trong chế độ ràng buộc/danh sách cho phép"
                    )
                }),
            ));
        }
        None
    }

    fn call_bridge_unavailable(&self) -> (u16, Value) {
        (503, json!({ "error": CALL_BRIDGE_UNAVAILABLE }))
    }

    async fn call_make(&self, args: &Value) -> (u16, Value) {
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
        if let Err(e) = self.config.check_thread_allowed(partner_id) {
            return (400, json!({ "error": e }));
        }
        let hint = match self.resolve_bound_thread_is_group().await {
            Ok(h) => h,
            Err(e) => return (400, json!({ "error": e })),
        };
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
            .unwrap_or_else(|| super::config::is_group_thread_alias(partner_id));
        if let Err(e) = self.config.check_thread_bound_typed_with_hint(
            "zalo_call_make",
            Some(partner_id),
            is_group,
            hint,
        ) {
            return (400, json!({ "error": e }));
        }
        let Some(bridge) = self.call_bridge() else {
            return self.call_bridge_unavailable();
        };
        if !bridge.make_call(partner_id, partner_name, None, is_video, is_group) {
            return self.call_bridge_unavailable();
        }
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
        if let Some(reject) = self.call_active_scope_denied("zalo_call_answer") {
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
        if !bridge.answer_call(accept, cam_start_off, "") {
            return self.call_bridge_unavailable();
        }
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
        if let Some(reject) = self.call_active_scope_denied("zalo_call_media") {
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
        if !bridge.set_media_state(mic_on, cam_on) {
            return self.call_bridge_unavailable();
        }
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
        if let Some(reject) = self.call_active_scope_denied("zalo_call_invite") {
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
        if !bridge.invite_group_members(user_ids) {
            return self.call_bridge_unavailable();
        }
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
        if let Some(reject) = self.call_active_scope_denied("zalo_call_end") {
            return reject;
        }
        let Some(bridge) = self.call_bridge() else {
            return self.call_bridge_unavailable();
        };
        if !bridge.end_call() {
            return self.call_bridge_unavailable();
        }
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
        if let Some(reject) = self.call_write_denied("zalo_call_audio") {
            return reject;
        }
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
        if let Some(reject) = self.call_write_denied("zalo_call_virtual_media") {
            return reject;
        }
        (
            400,
            json!({
                "error": "Chưa hỗ trợ: nguồn camera/micro ảo qua MCP chưa có API CallBridge tương ứng"
            }),
        )
    }

    /// Dispatch one call tool by name, returning `None` for tools outside this slice.
    ///
    /// Mutating tools honor read-only mode. `zalo_call_make` honors the thread allow-list and the
    /// typed `--thread` binding. The active-call tools (`zalo_call_answer`, `zalo_call_media`,
    /// `zalo_call_invite`, `zalo_call_end`) fail closed in bound mode and allow-list mode because
    /// the active call's thread is unknown: blocked_on:
    /// `CallBridge::active_call_thread(&self) -> Option<(String, bool)>`.
    /// A process without an injected [`CallBridge`] (or a bridge whose command channel is closed)
    /// answers with a Vietnamese unavailable error.
    pub async fn execute_call_tool(&self, name: &str, args: &Value) -> Option<(u16, Value)> {
        let out = match name {
            "zalo_call_make" => self.call_make(args).await,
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
