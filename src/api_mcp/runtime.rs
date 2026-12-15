//! Headless MCP runtime: session snapshot/ownership, history access, auto-reply rules, and
//! the HTTP MCP session registry shared by the protocol and transport layers.
//!
//! This is a wiring seam: `runtime-calls` owns live Zalo sync, call/voice flows, and event
//! producers. The transport slice keeps the shared plumbing it needs to serve requests.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock};

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use tokio::sync::{watch, Mutex};

use crate::chat;
use crate::scheduler;
use crate::session::Session;
use crate::store::{self, MessageStore};

/// Vietnamese error shown when a SQLite profile belongs to another account or nobody is logged in.
pub const PROFILE_ACCESS_ERROR: &str = "Hồ sơ dữ liệu thuộc tài khoản khác hoặc chưa đăng nhập";
/// JSON-RPC error code mapped to [`PROFILE_ACCESS_ERROR`] (HTTP 403 on the REST surface).
pub const PROFILE_ACCESS_RPC_CODE: i64 = -32000;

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

/// Shared headless runtime powering the MCP server and local REST API.
pub struct McpRuntime {
    /// Live Zalo session.
    pub session: Arc<Mutex<Session>>,
    /// Explicitly configured SQLite path (empty means derive from the active UIN).
    pub db_path: String,
    /// Guardrail configuration.
    pub config: Arc<super::config::McpConfig>,
    /// Event bus feeding notifications, SSE, and resources.
    pub events: Arc<super::events::McpEventBus>,
    /// Subscribed resource URIs.
    pub subscriptions: Arc<StdMutex<HashSet<String>>>,
    /// Current MCP log level.
    pub log_level: Arc<StdMutex<String>>,
    download_hook: RwLock<Option<DownloadHook>>,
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
        config: super::config::McpConfig,
    ) -> Arc<Self> {
        let (shutdown_tx, _) = watch::channel(false);
        Arc::new(Self {
            session,
            db_path,
            config: Arc::new(config),
            events: Arc::new(super::events::McpEventBus::new()),
            subscriptions: Arc::new(StdMutex::new(HashSet::new())),
            log_level: Arc::new(StdMutex::new("info".to_string())),
            download_hook: RwLock::new(None),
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

    /// Start background sync workers.
    ///
    /// Seam: `runtime-calls` owns the WebSocket/polling/scheduler loops; the transport slice
    /// starts nothing here.
    pub fn start_background_workers(&self) {
        self.workers_started.store(true, Ordering::SeqCst);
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
        ev: &super::events::McpEvent,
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
}
