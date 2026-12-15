//! Fire-and-forget OS desktop banners + notification sound for chat events.
//!
//! Chat notifications reuse the updater's delivery so there is one banner
//! backend; the `DailyNotifier` helper is NOT used: its payload is a hardcoded
//! generic string and cannot carry chat text.

#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

/// Process-local OS-banner suppression for the remote GUI process (ADR 0005 D7).
///
/// In the two-process architecture the daemon is the sole OS banner sender:
/// a remote (IPC-attached) GUI must never send its own banners, or every
/// chat generates duplicate banners and banner clicks route to a process
/// that cannot open the conversation reliably. Defaults to `false`, so
/// standalone and one-shot CLI behaviour is unchanged.
static OS_BANNERS_SUPPRESSED: AtomicBool = AtomicBool::new(false);

/// Suppress (or re-enable) OS banners for this process.
///
/// Called by the remote GUI process at startup; see [`OS_BANNERS_SUPPRESSED`].
pub fn set_os_banners_suppressed(suppressed: bool) {
    OS_BANNERS_SUPPRESSED.store(suppressed, Ordering::Relaxed);
}

/// Whether this process must not send OS banners.
///
/// See [`set_os_banners_suppressed`].
pub fn os_banners_suppressed() -> bool {
    OS_BANNERS_SUPPRESSED.load(Ordering::Relaxed)
}

/// Desktop id GNOME uses to attribute our notifications to this application.
///
/// GNOME groups notifications per application, resolved from the `desktop-entry`
/// hint (falling back to `<app_name>.desktop`). `notify-send` runs as a fresh
/// process per banner, so without a resolvable id GNOME keys each banner on
/// `${pid}${app_name}` and every notification becomes its own group.
#[cfg(target_os = "linux")]
static DESKTOP_ENTRY: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Id to send as `desktop-entry`, or the fallback if [`prewarm`] has not run.
///
/// Only reads a cached value: the application directories are searched in
/// [`prewarm`], before the event loop, so notifying from the UI thread never
/// touches disk.
#[cfg(target_os = "linux")]
pub fn desktop_entry() -> &'static str {
    DESKTOP_ENTRY.get().map(String::as_str).unwrap_or(FALLBACK_ID)
}

/// Id used when no desktop file matches the running application.
#[cfg(target_os = "linux")]
const FALLBACK_ID: &str = "ctdozlite";

/// What activating a notification does, once the app registered it.
#[cfg(target_os = "linux")]
static OPEN_REQUESTED:
    std::sync::Mutex<Option<std::sync::Arc<dyn Fn(Option<String>) + Send + Sync>>> =
    std::sync::Mutex::new(None);

/// What a sent banner was tagged with, handed back when an action fires.
///
/// The thread id travels with the banner's notification id (the association
/// the default click already used); a call banner additionally carries its
/// server call id and caller id so answer/reject reach the ringing call.
#[cfg(target_os = "linux")]
#[derive(Clone, Debug, PartialEq, Eq)]
struct BannerClick {
    thread: Option<String>,
    call: Option<(i64, String)>,
}

/// Notification ids carrying banner actions, oldest first.
///
/// Bounded: an id that is never clicked must not accumulate for the life of
/// the process.
#[cfg(target_os = "linux")]
static CLICKABLE_IDS: std::sync::Mutex<std::collections::VecDeque<(u32, BannerClick)>> =
    std::sync::Mutex::new(std::collections::VecDeque::new());

/// Most notification ids remembered at once.
#[cfg(target_os = "linux")]
const MAX_CLICKABLE_IDS: usize = 32;

/// Unique bus name of the connection a listener was started for.
///
/// The notifier may reconnect after a transport error, and a click is unicast
/// to the connection that sent the notification: a listener must then follow
/// the new connection, so this records which one is armed.
#[cfg(target_os = "linux")]
static ARMED_CONNECTION: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// A non-default banner action the user invoked, carrying the ids its banner
/// was tagged with.
///
/// Dispatched to the process that sent the banner (the daemon in the
/// two-process architecture), never to a remote GUI viewer: the D-Bus signal
/// is unicast to the sender's connection.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub enum BannerAction {
    /// "Trả lời" on a message banner: open the GUI on `thread_id` with the
    /// composer focused.
    ///
    /// GNOME has no inline reply field, so this deliberately routes through
    /// the normal show/open path instead of fabricating one.
    Reply {
        /// Conversation the banner was about.
        thread_id: String,
    },
    /// "Nghe máy" on a call banner.
    AnswerCall {
        /// Server call id the banner was tagged with.
        call_id: i64,
        /// Caller/conversation id the banner was tagged with.
        caller_id: String,
    },
    /// "Từ chối" on a call banner.
    RejectCall {
        /// Server call id the banner was tagged with.
        call_id: i64,
        /// Caller/conversation id the banner was tagged with.
        caller_id: String,
    },
}

/// Callback stored by [`set_banner_action_callback`].
#[cfg(target_os = "linux")]
type BannerActionCallback = std::sync::Arc<dyn Fn(BannerAction) + Send + Sync>;

/// Receives [`BannerAction`]s on Linux; empty on other platforms.
#[cfg(target_os = "linux")]
static BANNER_ACTION_REQUESTED: std::sync::Mutex<Option<BannerActionCallback>> =
    std::sync::Mutex::new(None);

/// Thread whose composer must focus once it is the selected conversation.
///
/// Process-local: it serves the standalone GUI, where the action listener and
/// the window share a process. In two-process mode the daemon owns the
/// listener, so the GUI focuses the composer through the window-arrival latch
/// in `gui::modals` instead.
static BANNER_REPLY_FOCUS: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Ask that the composer be focused once `thread_id` is the selected thread.
pub fn request_banner_reply_focus(thread_id: String) {
    *BANNER_REPLY_FOCUS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(thread_id);
}

/// The thread waiting for composer focus, if any.
pub fn banner_reply_focus_pending() -> Option<String> {
    BANNER_REPLY_FOCUS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// Clear the pending composer-focus request after the GUI applied it.
pub fn clear_banner_reply_focus() {
    *BANNER_REPLY_FOCUS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

/// Register what a non-default banner action does (reply / answer / reject).
///
/// Registration is intentionally NOT gated on [`os_banners_suppressed`]: that
/// flag only stops this process from *sending* banners and playing its chime.
/// The process that owns banners must always be able to arm action handling,
/// and the listener dispatch never consults the flag either, so actions on
/// already-displayed banners keep working even if suppression is toggled
/// afterwards. Suppression gates sending, never receiving.
pub fn set_banner_action_callback(callback: impl Fn(BannerAction) + Send + Sync + 'static) {
    #[cfg(target_os = "linux")]
    {
        *BANNER_ACTION_REQUESTED
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(std::sync::Arc::new(callback));
    }
    #[cfg(not(target_os = "linux"))]
    let _ = callback;
}

/// Action key/label pairs for a Linux banner: always the default open, plus
/// "Trả lời" for a thread-tagged message banner, plus answer/reject for a
/// call-tagged banner.
///
/// Pure so it is unit-testable without a session bus.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn notification_action_list(has_thread: bool, has_call: bool) -> Vec<&'static str> {
    let mut actions = vec!["default", "Mở ctdozlite"];
    if has_call {
        actions.extend(["answer_call", "Nghe máy", "reject_call", "Từ chối"]);
    } else if has_thread {
        actions.extend(["reply", "Trả lời"]);
    }
    actions
}

/// Register what activating a notification does (opening the app, optionally on
/// the conversation the banner was about).
///
/// Like [`set_banner_action_callback`], registration is never gated on banner
/// suppression: suppression stops sending, not receiving clicks.
pub fn set_open_callback(callback: impl Fn(Option<String>) + Send + Sync + 'static) {
    #[cfg(target_os = "linux")]
    {
        *OPEN_REQUESTED
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(std::sync::Arc::new(callback));
    }
    #[cfg(not(target_os = "linux"))]
    let _ = callback;
}

/// Listen for `org.freedesktop.Notifications.ActionInvoked` on `conn`.
///
/// The signal is addressed to the connection that sent the notification (GNOME
/// unicasts it to the sender's unique name), so it must be read on that very
/// connection - a separate connection never sees a real click.
#[cfg(target_os = "linux")]
fn ensure_action_listener(conn: &zbus::blocking::Connection) {
    let unique = conn.unique_name().map(|name| name.to_string()).unwrap_or_default();
    {
        let mut armed = ARMED_CONNECTION
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if armed.as_deref() == Some(unique.as_str()) {
            return;
        }
        // A reconnected notifier gets a fresh listener; the old thread stays on
        // the old (kept alive) connection and simply never matches again.
        *armed = Some(unique);
    }
    {
        let connection = conn.inner().clone();
        let spawned = std::thread::Builder::new()
            .name("os-notify-actions".into())
            .spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                runtime.block_on(async move {
                    let Ok(rule) = zbus::MatchRule::builder()
                        .msg_type(zbus::message::Type::Signal)
                        .interface("org.freedesktop.Notifications")
                        .and_then(|builder| builder.member("ActionInvoked"))
                        // Only the notification server may trigger the action.
                        .and_then(|builder| builder.sender("org.freedesktop.Notifications"))
                        .map(|builder| builder.build())
                    else {
                        crate::logger::log_error(
                            "os_notify::action_listener",
                            "không tạo được match rule",
                        );
                        return;
                    };
                    let Ok(mut messages) =
                        zbus::MessageStream::for_match_rule(rule, &connection, Some(16)).await
                    else {
                        crate::logger::log_error(
                            "os_notify::action_listener",
                            "không đăng ký được match rule",
                        );
                        return;
                    };
                    use futures_util::StreamExt;
                    while let Some(message) = messages.next().await {
                        let Ok(message) = message else {
                            continue;
                        };
                        let Ok((id, action)) = message.body().deserialize::<(u32, String)>()
                        else {
                            continue;
                        };
                        let click = {
                            let ids = CLICKABLE_IDS
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            ids.iter()
                                .find(|(known, _)| *known == id)
                                .map(|(_, click)| click.clone())
                        };
                        let Some(click) = click else {
                            continue;
                        };
                        let Some(outcome) = click_outcome(&action, &click) else {
                            continue;
                        };
                        {
                            let mut ids = CLICKABLE_IDS
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            if let Some(index) = ids.iter().position(|(known, _)| *known == id) {
                                ids.remove(index);
                            }
                        }
                        match outcome {
                            ClickOutcome::Open(tag) => {
                                let callback = OPEN_REQUESTED
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                                    .clone();
                                if let Some(callback) = callback {
                                    callback(tag);
                                }
                            }
                            ClickOutcome::Act(action) => {
                                let reply_thread = match &action {
                                    BannerAction::Reply { thread_id } => Some(thread_id.clone()),
                                    _ => None,
                                };
                                if let Some(thread_id) = &reply_thread {
                                    request_banner_reply_focus(thread_id.clone());
                                }
                                let callback = BANNER_ACTION_REQUESTED
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                                    .clone();
                                if let Some(callback) = callback {
                                    callback(action);
                                } else if let Some(thread_id) = reply_thread {
                                    let open = OPEN_REQUESTED
                                        .lock()
                                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                                        .clone();
                                    if let Some(open) = open {
                                        open(Some(thread_id));
                                    }
                                }
                            }
                        }
                    }
                });
            });
        if let Err(err) = spawned {
            crate::logger::log_error("os_notify::action_listener", &err.to_string());
        }
    }
}

/// What an invoked action key does, resolved against the banner's tag.
#[cfg(target_os = "linux")]
#[derive(Clone, Debug, PartialEq, Eq)]
enum ClickOutcome {
    /// The default action: open the app, optionally on a conversation.
    Open(Option<String>),
    /// A non-default action (reply / answer / reject).
    Act(BannerAction),
}

/// Map a D-Bus action key to what it invokes.
///
/// `None` means the key is not one this banner attached, so the caller must
/// ignore it and keep the banner's entry. An action whose required tag is
/// missing is also ignored rather than guessed at.
#[cfg(target_os = "linux")]
fn click_outcome(action: &str, click: &BannerClick) -> Option<ClickOutcome> {
    match action {
        "default" | "open" => Some(ClickOutcome::Open(click.thread.clone())),
        "reply" => click
            .thread
            .clone()
            .map(|thread_id| ClickOutcome::Act(BannerAction::Reply { thread_id })),
        "answer_call" => click.call.clone().map(|(call_id, caller_id)| {
            ClickOutcome::Act(BannerAction::AnswerCall {
                call_id,
                caller_id,
            })
        }),
        "reject_call" => click.call.clone().map(|(call_id, caller_id)| {
            ClickOutcome::Act(BannerAction::RejectCall {
                call_id,
                caller_id,
            })
        }),
        _ => None,
    }
}

/// Resolve [`desktop_entry`] before the first notification can be sent.
///
/// Runs on the startup thread ahead of the event loop, so neither a frame nor a
/// banner can ever see an unresolved id; the search hits the user's own
/// application directory first.
pub fn prewarm() {
    // Best-effort: only the first call resolves; later calls keep the cached id.
    #[cfg(target_os = "linux")]
    let _ = DESKTOP_ENTRY.set(resolve_linux_desktop_entry());
}

/// AppImage tools install the desktop file under a version-suffixed name
/// (`ctdozlite.appimage_0_1_8-beta.desktop`), so a hard-coded id does not
/// resolve; match the `Exec` line against the running AppImage instead.
#[cfg(target_os = "linux")]
fn resolve_linux_desktop_entry() -> String {
    let appimage = std::env::var("APPIMAGE").ok();
    let exe = std::env::current_exe()
        .ok()
        .map(|p| p.to_string_lossy().into_owned());
    for dir in desktop_dirs() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("desktop") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Some(exec) = text.lines().find_map(|line| line.strip_prefix("Exec=")) else {
                continue;
            };
            if exec_matches(exec, appimage.as_deref(), exe.as_deref()) {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    return stem.to_owned();
                }
            }
        }
    }
    FALLBACK_ID.to_owned()
}

/// Split a desktop `Exec=` line into arguments, honouring quotes.
///
/// Not a full shell parser: an `Exec` value only needs quoting to keep spaces in
/// one argument, and a backslash inside quotes escapes the next character.
#[cfg(target_os = "linux")]
fn split_exec_args(exec: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut quote: Option<char> = None;
    let mut chars = exec.chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) => {
                if c == '\\' {
                    if let Some(next) = chars.next() {
                        current.push(next);
                    }
                } else if c == q {
                    quote = None;
                } else {
                    current.push(c);
                }
            }
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                started = true;
            }
            None if c.is_whitespace() => {
                if started {
                    args.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            None => {
                current.push(c);
                started = true;
            }
        }
    }
    if started {
        args.push(current);
    }
    args
}

/// Whether a desktop `Exec=` line launches this AppImage or executable.
///
/// Compares whole parsed arguments, never substrings: one desktop file's path
/// can be a prefix of another's (`…/ctdozlite.appimage` vs
/// `…/ctdozlite.appimage_1_0`), and a target mentioned inside a quoted shell
/// command (`sh -c "echo …/ctdozlite.appimage"`) must not match either. Quoting
/// is respected, so an executable path with spaces still matches. Public so it
/// is covered from `tests/os_notify_desktop_entry.rs`.
#[cfg(target_os = "linux")]
pub fn exec_matches(exec: &str, appimage: Option<&str>, exe: Option<&str>) -> bool {
    let targets: Vec<&str> = [appimage, exe]
        .into_iter()
        .flatten()
        .filter(|p| !p.is_empty())
        .collect();
    if targets.is_empty() {
        return false;
    }
    split_exec_args(exec)
        .iter()
        .any(|arg| targets.contains(&arg.as_str()))
}

/// Application directories to search, the user's own first.
#[cfg(target_os = "linux")]
fn desktop_dirs() -> Vec<std::path::PathBuf> {
    let mut dirs = Vec::new();
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty());
    if let Some(home) = home {
        let data_home = std::env::var_os("XDG_DATA_HOME")
            .filter(|d| !d.is_empty())
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(&home).join(".local/share"));
        dirs.push(data_home.join("applications"));
    }
    // An empty XDG_DATA_DIRS means "unset", not "no system directories".
    let data_dirs =
        std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".to_owned());
    let data_dirs = if data_dirs.is_empty() {
        "/usr/local/share:/usr/share".to_owned()
    } else {
        data_dirs
    };
    for dir in data_dirs.split(':').filter(|d| !d.is_empty()) {
        dirs.push(std::path::PathBuf::from(dir).join("applications"));
    }
    dirs
}

/// Collapse whitespace/newlines and truncate to `max_chars` characters
/// (char boundary safe). Appends "…" when truncated.
pub(crate) fn compact_text(raw: &str, max_chars: usize) -> String {
    let collapsed = raw
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_string();
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    let mut out: String = collapsed.chars().take(max_chars).collect();
    out.push('…');
    out
}

/// Escape for embedding inside a double-quoted AppleScript string literal.
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
pub(crate) fn escape_osascript(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Legacy single-quote escaper, kept for unit-test compatibility.
/// The Windows notifier no longer interpolates text into PowerShell code
/// (see `dispatch`); it passes title/body via environment variables instead.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn escape_powershell_single(s: &str) -> String {
    s.replace('\'', "''")
}

/// One banner handed to the notifier thread.
#[cfg(target_os = "linux")]
struct Banner {
    title: String,
    body: String,
    icon: String,
    /// Conversation this banner is about, handed back when it is activated.
    tag: Option<String>,
    /// Ringing call this banner is about: `(call_id, caller_id)`. Carries the
    /// answer/reject actions; `None` for plain message banners.
    call: Option<(i64, String)>,
}

/// Banners are sent from this process over D-Bus, not through `notify-send`.
///
/// GNOME keys a notification source on the application, then destroys that
/// source when the *sender's* bus name vanishes (`_onNameVanished` in the
/// shell's `notificationDaemon.js`). A `notify-send` child exits immediately, so
/// its notifications are removed as soon as they arrive — the reason they never
/// appeared. Only a long-lived sender survives, which means the app itself.
#[cfg(target_os = "linux")]
static BANNERS: std::sync::Mutex<Option<Notifier>> = std::sync::Mutex::new(None);

/// Set by [`shutdown`], so no notifier thread is respawned as the GUI exits.
#[cfg(target_os = "linux")]
static STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The notifier thread's sender and handle, kept so [`shutdown`] can end it.
///
/// A `Mutex` (Tier 4) and not a channel: the notifier is a process-wide singleton
/// that `notify()` writes from the UI thread and that `on_exit` shuts down, so
/// only an owner-shared cell fits. The critical section checks one flag and sends
/// on an unbounded channel — no I/O, so it never blocks the UI thread.
#[cfg(target_os = "linux")]
struct Notifier {
    tx: std::sync::mpsc::Sender<Banner>,
    handle: std::thread::JoinHandle<()>,
}

/// Queue a banner, spawning the notifier thread on first use.
#[cfg(target_os = "linux")]
fn enqueue(banner: Banner) {
    let mut slot = BANNERS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if STOP.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    if slot.is_none() {
        let (tx, rx) = std::sync::mpsc::channel();
        // Publish the sender only once the worker owns the receiver: a failed
        // spawn must leave the slot empty so the next banner retries, instead of
        // writing into a channel no thread will ever read.
        match std::thread::Builder::new()
            .name("os-notify".to_owned())
            .spawn(move || notifier_loop(rx))
        {
            Ok(handle) => *slot = Some(Notifier { tx, handle }),
            Err(_) => return,
        }
    }
    if let Some(notifier) = slot.as_ref() {
        // Best-effort: the receiver only closes on shutdown or a thread panic.
        let _ = notifier.tx.send(banner);
    }
}

/// Take the notifier, close its channel, and join it with a bounded wait.
///
/// Closing the last sender lets the loop drain what is queued, then end. The
/// wait is bounded because the notifier may sit inside a D-Bus call to a wedged
/// daemon; a detached joiner reports completion so the caller never hangs.
#[cfg(target_os = "linux")]
fn stop_and_join(timeout: std::time::Duration) {
    let taken = BANNERS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    let Some(Notifier { tx, handle }) = taken else {
        return;
    };
    drop(tx);
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = handle.join();
        // Best-effort: the waiter may have timed out already.
        let _ = done_tx.send(());
    });
    let _ = done_rx.recv_timeout(timeout);
}

/// Stop the notifier and wait (bounded) for it; called when the GUI exits.
pub fn shutdown() {
    #[cfg(target_os = "linux")]
    {
        STOP.store(true, std::sync::atomic::Ordering::Relaxed);
        stop_and_join(std::time::Duration::from_millis(500));
    }
}

/// Open the session bus with a method timeout.
///
/// Without a deadline a wedged notification daemon would block the notifier
/// thread forever, and every later banner would pile up unsent behind it. The
/// timeout turns that into a failed call so the loop keeps draining; a reply from
/// a live daemon is unaffected.
#[cfg(target_os = "linux")]
fn connect() -> Option<zbus::blocking::Connection> {
    zbus::blocking::connection::Builder::session()
        .ok()
        .and_then(|builder| {
            builder
                .method_timeout(std::time::Duration::from_secs(5))
                .build()
                .ok()
        })
}

/// Best-effort `notify-send` fallback for when no D-Bus connection is available.
///
/// It uses the same session bus, so it only helps when the connect failed for a
/// reason other than a missing bus; the banner then shows ungrouped.
#[cfg(target_os = "linux")]
fn fallback_notify_send(banner: &Banner) {
    let _ = std::process::Command::new("notify-send")
        .arg("-a")
        .arg("ctdozlite")
        .arg("-i")
        .arg(&banner.icon)
        .arg("--")
        .arg(&banner.title)
        .arg(&banner.body)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

/// Owns the session-bus connection, so the busy part never runs on the UI thread.
#[cfg(target_os = "linux")]
fn notifier_loop(rx: std::sync::mpsc::Receiver<Banner>) {
    let mut conn: Option<zbus::blocking::Connection> = None;
    while let Ok(banner) = rx.recv() {
        if conn.is_none() {
            conn = connect();
        }
        let Some(open) = conn.as_ref() else {
            fallback_notify_send(&banner);
            continue;
        };
        // Clicks are unicast to this connection, so the listener starts here.
        ensure_action_listener(open);
        if let Err(err) = send_banner(open, &banner) {
            // A `MethodError` is a definitive reply from a live daemon, so the
            // connection stays. Any other error means the transport is suspect:
            // drop it and reconnect on the next banner. The banner is not
            // retried, because a lost reply may already have delivered it and a
            // resend would post a duplicate.
            if !matches!(err, zbus::Error::MethodError(..)) {
                conn = None;
            }
        }
    }
}

/// `org.freedesktop.Notifications.Notify`, carrying the desktop-entry hint.
#[cfg(target_os = "linux")]
fn send_banner(
    conn: &zbus::blocking::Connection,
    banner: &Banner,
) -> zbus::Result<()> {
    use std::collections::HashMap;
    use zbus::zvariant::{Str, Value};

    let entry = Value::Str(Str::from(desktop_entry()));
    let mut hints: HashMap<&str, &Value<'_>> = HashMap::new();
    hints.insert("desktop-entry", &entry);
    let reply = conn.call_method(
        Some("org.freedesktop.Notifications"),
        "/org/freedesktop/Notifications",
        Some("org.freedesktop.Notifications"),
        "Notify",
        &(
            "ctdozlite",
            0u32,
            banner.icon.as_str(),
            banner.title.as_str(),
            banner.body.as_str(),
            notification_action_list(banner.tag.is_some(), banner.call.is_some()),
            hints,
            -1i32,
        ),
    )?;
    let id: u32 = reply.body().deserialize()?;
    let mut ids = CLICKABLE_IDS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // Cap first, then append: the list never exceeds its bound, not even
    // between the two statements.
    while ids.len() >= MAX_CLICKABLE_IDS {
        ids.pop_front();
    }
    ids.push_back((
        id,
        BannerClick {
            thread: banner.tag.clone(),
            call: banner.call.clone(),
        },
    ));
    Ok(())
}

#[allow(unused_variables)]
fn dispatch(title: &str, body: &str, linux_icon: &str, mac_sound: Option<&str>) {
    dispatch_tagged(title, body, linux_icon, mac_sound, None, None);
}

/// [`dispatch`], remembering `tag` (a conversation id) for the click handler
/// and `call` (`(call_id, caller_id)`) for answer/reject actions.
#[allow(unused_variables)]
fn dispatch_tagged(
    title: &str,
    body: &str,
    linux_icon: &str,
    mac_sound: Option<&str>,
    tag: Option<String>,
    call: Option<(i64, String)>,
) {
    let title = compact_text(title, 80);
    let body = compact_text(body, 240);
    if title.is_empty() && body.is_empty() {
        return;
    }
    if os_banners_suppressed() {
        return;
    }

    #[cfg(target_os = "macos")]
    {
        let script = match mac_sound {
            Some(sound) => format!(
                "display notification \"{}\" with title \"{}\" sound name \"{sound}\"",
                escape_osascript(&body),
                escape_osascript(&title),
            ),
            None => format!(
                "display notification \"{}\" with title \"{}\"",
                escape_osascript(&body),
                escape_osascript(&title),
            ),
        };
        let _ = std::process::Command::new("osascript")
            .args(["-e", &script])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }

    #[cfg(target_os = "linux")]
    {
        enqueue(Banner {
            title: title.clone(),
            body: body.clone(),
            icon: linux_icon.to_owned(),
            tag,
            call,
        });
    }

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        // Pass notification text as data (environment), never as PowerShell code:
        // even doubled `''` escaping is fragile against smart-quote/encoding
        // edge cases (`’; Start-Process calc; ’x`). The script below contains
        // no interpolated text; it reads the literal values from the environment.
        let ps_script =
            "Add-Type -AssemblyName System.Windows.Forms; \
             $n = New-Object System.Windows.Forms.NotifyIcon; \
             $n.Icon = [System.Drawing.SystemIcons]::Information; \
             $n.BalloonTipTitle = $env:CTDOZLITE_NOTIFY_TITLE; \
             $n.BalloonTipText = $env:CTDOZLITE_NOTIFY_BODY; \
             $n.Visible = $true; \
             $n.ShowBalloonTip(6000); \
             Start-Sleep -Seconds 6; \
             $n.Dispose();";
        let _ = std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-Command",
                ps_script,
            ])
            .env("CTDOZLITE_NOTIFY_TITLE", &title)
            .env("CTDOZLITE_NOTIFY_BODY", &body)
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = (title, body, linux_icon, mac_sound, tag, call);
    }
}

/// Post a generic chat OS banner (no bundled sound; sound goes through
/// [`play_notification_sound`] so the settings toggle stays authoritative).
pub fn notify(title: &str, body: &str) {
    dispatch(title, body, "dialog-information", None);
}

/// Post the updater banner, preserving its historical `Glass` sound on macOS.
pub fn notify_update(title: &str, body: &str) {
    dispatch(title, body, "software-update-available", Some("Glass"));
}

/// Post one updater banner that must outlive a one-shot (CLI) process.
///
/// GNOME removes a notification when its sender leaves the bus, so the
/// app-owned path cannot serve `--check-update`, which exits at once. A plain
/// `notify-send` child keeps the banner readable; grouping is irrelevant for a
/// single banner when no GUI is running.
#[cfg(target_os = "linux")]
pub fn notify_update_detached(title: &str, body: &str) {
    let title = compact_text(title, 80);
    let body = compact_text(body, 240);
    if title.is_empty() && body.is_empty() {
        return;
    }
    let _ = std::process::Command::new("notify-send")
        .arg("-a")
        .arg("ctdozlite")
        .arg("-i")
        .arg("software-update-available")
        .arg("--")
        .arg(&title)
        .arg(&body)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

/// Off Linux the updater banner already outlives the process.
#[cfg(not(target_os = "linux"))]
pub fn notify_update_detached(title: &str, body: &str) {
    notify_update(title, body);
}

/// Post one banner per new-message thread (at most 3), plus a summary banner
/// when more threads have unread mail. No-op on an empty slice.
pub fn notify_chat_batch(banners: &[(String, String)]) {
    if banners.is_empty() {
        return;
    }
    for (title, body) in banners.iter().take(3) {
        notify(title, body);
    }
    if banners.len() > 3 {
        notify(
            "ctdozlite",
            &format!("… và {} hội thoại khác có tin nhắn mới", banners.len() - 3),
        );
    }
}

/// [`notify_chat_batch`] where each banner opens its conversation on click.
pub fn notify_chat_batch_tagged(banners: &[(String, String, Option<String>)]) {
    if banners.is_empty() {
        return;
    }
    for (title, body, tag) in banners.iter().take(3) {
        dispatch_tagged(title, body, "dialog-information", None, tag.clone(), None);
    }
    if banners.len() > 3 {
        notify(
            "ctdozlite",
            &format!("… và {} hội thoại khác có tin nhắn mới", banners.len() - 3),
        );
    }
}

/// Post an incoming-call banner tagged with its call and caller ids.
///
/// On Linux the banner carries "Nghe máy"/"Từ chối" actions in addition to the
/// default open; invoking one dispatches [`BannerAction::AnswerCall`] /
/// [`BannerAction::RejectCall`] to the banner-owning process (the daemon in
/// two-process mode), which executes the call command itself. On macOS the
/// `osascript` path has no actions (see `native_notifications.rs` for the
/// helper capability gate) and on Windows the PowerShell balloon has no click
/// callback, so there the banner is informational only - no action is faked.
pub fn notify_call_tagged(title: &str, body: &str, call_id: i64, caller_id: &str) {
    dispatch_tagged(
        title,
        body,
        "dialog-information",
        None,
        Some(caller_id.to_owned()),
        Some((call_id, caller_id.to_owned())),
    );
}

/// Banner body for a reaction on one of my own messages.
/// `reactor` is the display name (or uid fallback), `emoji` the reaction glyph
/// (empty for legacy payloads → generic "cảm xúc"), `snippet` the reacted-to
/// message text (may be empty).
pub(crate) fn reaction_banner_body(reactor: &str, emoji: &str, snippet: &str) -> String {
    let reactor = reactor.trim();
    let what = {
        let e = emoji.trim();
        if e.is_empty() {
            "cảm xúc".to_string()
        } else {
            e.to_string()
        }
    };
    let mut body = format!("{reactor} đã thả {what} vào tin nhắn của bạn");
    let snippet = compact_text(snippet, 120);
    if !snippet.is_empty() {
        body.push_str(&format!(": {snippet}"));
    }
    body
}

/// Play the notification sound once, fire-and-forget. Only call when both
/// `enable_notifications` and `play_notification_sound` are on.
pub fn play_notification_sound() {
    // Suppression gate (fix wave): a remote GUI process must never play
    // its own chime; the daemon is the sole sound sender (ADR 0005 D7).
    if os_banners_suppressed() {
        return;
    }
    #[cfg(target_os = "macos")]
    {
        for candidate in [
            "/System/Library/Sounds/Glass.aiff",
            "/System/Library/Sounds/Ping.aiff",
        ] {
            if Path::new(candidate).exists() {
                let _ = std::process::Command::new("afplay")
                    .arg(candidate)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn();
                break;
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        let mut played = false;
        let ogg = "/usr/share/sounds/freedesktop/stereo/message.oga";
        if Path::new(ogg).exists() {
            played = std::process::Command::new("paplay")
                .arg(ogg)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .is_ok();
        }
        if !played {
            let _ = std::process::Command::new("canberra-gtk-play")
                .args(["-i", "message"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
        }
    }

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-Command",
                "[System.Media.SystemSounds]::Asterisk.Play();",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn os_banners_suppressed_defaults_to_false_and_round_trips() {
        // NOTE: this is the only test touching `OS_BANNERS_SUPPRESSED`; test
        // threads share process statics, so no parallel test may set it.
        assert!(!os_banners_suppressed());
        set_os_banners_suppressed(true);
        assert!(os_banners_suppressed());
        set_os_banners_suppressed(false);
        assert!(!os_banners_suppressed());
    }

    #[test]
    fn notification_action_list_by_tag_kind() {
        assert_eq!(
            notification_action_list(false, false),
            ["default", "Mở ctdozlite"]
        );
        assert_eq!(
            notification_action_list(true, false),
            ["default", "Mở ctdozlite", "reply", "Trả lời"]
        );
        assert_eq!(
            notification_action_list(false, true),
            [
                "default",
                "Mở ctdozlite",
                "answer_call",
                "Nghe máy",
                "reject_call",
                "Từ chối"
            ]
        );
        // A call banner never offers the message-reply action.
        assert_eq!(
            notification_action_list(true, true),
            notification_action_list(false, true)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn click_outcome_routes_actions_to_their_tag() {
        let message = BannerClick {
            thread: Some("t-1".to_owned()),
            call: None,
        };
        assert_eq!(
            click_outcome("default", &message),
            Some(ClickOutcome::Open(Some("t-1".to_owned())))
        );
        assert_eq!(
            click_outcome("reply", &message),
            Some(ClickOutcome::Act(BannerAction::Reply {
                thread_id: "t-1".to_owned()
            }))
        );
        assert_eq!(click_outcome("answer_call", &message), None);
        assert_eq!(click_outcome("unknown", &message), None);
        let call = BannerClick {
            thread: Some("caller".to_owned()),
            call: Some((9, "caller".to_owned())),
        };
        assert_eq!(
            click_outcome("answer_call", &call),
            Some(ClickOutcome::Act(BannerAction::AnswerCall {
                call_id: 9,
                caller_id: "caller".to_owned()
            }))
        );
        assert_eq!(
            click_outcome("reject_call", &call),
            Some(ClickOutcome::Act(BannerAction::RejectCall {
                call_id: 9,
                caller_id: "caller".to_owned()
            }))
        );
        let untagged = BannerClick {
            thread: None,
            call: None,
        };
        assert_eq!(
            click_outcome("default", &untagged),
            Some(ClickOutcome::Open(None))
        );
        assert_eq!(click_outcome("reply", &untagged), None);
    }

    #[test]
    fn banner_reply_focus_round_trips() {
        // NOTE: like the suppression test above, this is the only test
        // touching `BANNER_REPLY_FOCUS`; it restores the empty state.
        clear_banner_reply_focus();
        assert_eq!(banner_reply_focus_pending(), None);
        request_banner_reply_focus("thread-42".to_owned());
        assert_eq!(banner_reply_focus_pending().as_deref(), Some("thread-42"));
        clear_banner_reply_focus();
        assert_eq!(banner_reply_focus_pending(), None);
    }
}
