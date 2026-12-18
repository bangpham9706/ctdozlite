//! Fire-and-forget OS desktop banners + notification sound for chat events.
//!
//! Chat notifications reuse the updater's delivery so there is one banner
//! backend; the `DailyNotifier` helper is NOT used: its payload is a hardcoded
//! generic string and cannot carry chat text.

#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::path::Path;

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
/// Only reads a cached value: the application directories are searched once on
/// the notifier thread ([`prewarm`]), so notifying from the UI thread never
/// touches disk.
#[cfg(target_os = "linux")]
pub fn desktop_entry() -> &'static str {
    DESKTOP_ENTRY.get().map(String::as_str).unwrap_or(FALLBACK_ID)
}

/// Id used when no desktop file matches the running application.
#[cfg(target_os = "linux")]
const FALLBACK_ID: &str = "ctdozlite";

/// Resolve [`desktop_entry`] before the first notification is sent.
///
/// Called at the start of the notifier thread, right before its first banner:
/// scanning the application directories there keeps the startup thread and the
/// event loop free, and the search still hits the user's own application
/// directory first. Best-effort: only the first call resolves; later calls keep
/// the cached id.
pub fn prewarm() {
    #[cfg(target_os = "linux")]
    let _ = DESKTOP_ENTRY.set(resolve_linux_desktop_entry());
}

/// AppImage tools install the desktop file under a version-suffixed name
/// (`ctdozlite.appimage_0_1_8-beta.desktop`), so a hard-coded id does not
/// resolve; match the `Exec` line against the running AppImage instead.
///
/// Only regular files (symlinks followed) are read: a FIFO named `*.desktop`
/// would block the notifier in `read_to_string` before its first banner.
#[cfg(target_os = "linux")]
fn resolve_linux_desktop_entry() -> String {
    let appimage = std::env::var("APPIMAGE").ok();
    let exe = std::env::current_exe()
        .ok()
        .map(|p| p.to_string_lossy().into_owned());
    resolve_linux_desktop_entry_in(&desktop_dirs(), appimage.as_deref(), exe.as_deref())
}

/// Resolve the desktop id from explicit application directories and targets.
///
/// Walks nested launchers below each `applications` directory and derives the
/// id from the relative path with `/` replaced by `-`, leaving top-level ids
/// unchanged. Public so it is covered from `tests/os_notify_desktop_entry.rs`.
#[cfg(target_os = "linux")]
pub fn resolve_linux_desktop_entry_in(
    dirs: &[std::path::PathBuf],
    appimage: Option<&str>,
    exe: Option<&str>,
) -> String {
    for dir in dirs {
        if let Some(id) = scan_desktop_dir(dir, dir, appimage, exe) {
            return id;
        }
    }
    FALLBACK_ID.to_owned()
}

/// Desktop-file id for a path below an `applications` directory.
///
/// Public so it is covered from `tests/os_notify_desktop_entry.rs`.
#[cfg(target_os = "linux")]
pub fn desktop_entry_id(applications_dir: &Path, path: &Path) -> Option<String> {
    let relative = path.strip_prefix(applications_dir).ok()?;
    let stem = relative.with_extension("");
    let id = stem.to_string_lossy();
    if id.is_empty() {
        return None;
    }
    Some(id.replace(std::path::MAIN_SEPARATOR, "-"))
}

#[cfg(target_os = "linux")]
fn scan_desktop_dir(
    root: &Path,
    dir: &Path,
    appimage: Option<&str>,
    exe: Option<&str>,
) -> Option<String> {
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            if let Some(id) = scan_desktop_dir(root, &path, appimage, exe) {
                return Some(id);
            }
            continue;
        }
        if path.extension().and_then(|e| e.to_str()) != Some("desktop") {
            continue;
        }
        if !std::fs::metadata(&path).is_ok_and(|meta| meta.is_file()) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Some(exec) = desktop_entry_exec(&text) else {
            continue;
        };
        if exec_matches(exec, appimage, exe) {
            if let Some(id) = desktop_entry_id(root, &path) {
                return Some(id);
            }
        }
    }
    None
}

/// The `Exec=` value of the `[Desktop Entry]` group, if any.
///
/// A desktop file may also carry `[Desktop Action …]` groups, each with its own
/// `Exec=` (such as "new window"); taking the first `Exec=` in the file would
/// attribute the app to an action's command. Only the main group identifies the
/// application. Whitespace around the `=` is ignored, as the format specifies.
///
/// Public so it is covered from `tests/os_notify_desktop_entry.rs`.
#[cfg(target_os = "linux")]
pub fn desktop_entry_exec(text: &str) -> Option<&str> {
    let mut in_main = false;
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if line.starts_with('[') {
            in_main = line == "[Desktop Entry]";
            continue;
        }
        if !in_main {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() == "Exec" {
            return Some(value.trim_start());
        }
    }
    None
}

/// Decode the desktop-file string escapes in an `Exec=` value.
///
/// The specification applies the general string escape rule before the Exec
/// quoting rules, so this runs before [`split_exec_args`]: `\s` space, `\n`
/// newline, `\t` tab, `\r` carriage return, `\\` backslash and `\$` dollar
/// (reserved by Exec quoting). Unknown escapes stay literal.
///
/// Public so it is covered from `tests/os_notify_desktop_entry.rs`.
#[cfg(target_os = "linux")]
pub fn decode_desktop_exec(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some('$') => out.push('$'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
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

/// The argument that names the launched program in a parsed `Exec` line.
///
/// Only the command position identifies the application: a target passed as a
/// file argument (`xdg-open /opt/ctdozlite.AppImage`) must not attribute the
/// banner to the file opener. A leading `env` is transparent, together with its
/// `VAR=value` assignments (AppImage integration launches
/// `env DESKTOPINTEGRATION=1 /path/appimage`).
#[cfg(target_os = "linux")]
fn exec_command(args: &[String]) -> Option<&str> {
    let mut idx = 0;
    if args
        .first()
        .is_some_and(|arg| arg == "env" || arg.ends_with("/env"))
    {
        idx = 1;
        while args.get(idx).is_some_and(|arg| arg.contains('=')) {
            idx += 1;
        }
    }
    args.get(idx).map(String::as_str)
}

/// Whether a desktop `Exec=` line launches this AppImage or executable.
///
/// The raw value is escape-decoded first (desktop files encode spaces as `\s`),
/// then split into arguments. Only the command position is compared, never any
/// argument and never a substring: one desktop file's path can be a prefix of
/// another's (`…/ctdozlite.appimage` vs `…/ctdozlite.appimage_1_0`), and a
/// target passed to another program (`xdg-open …/ctdozlite.appimage`, or
/// `sh -c "echo …/ctdozlite.appimage"`) must not match. Quoting is respected,
/// so an executable path with spaces still matches. Public so it is covered
/// from `tests/os_notify_desktop_entry.rs`.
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
    let args = split_exec_args(&decode_desktop_exec(exec));
    exec_command(&args).is_some_and(|arg| targets.contains(&arg))
}

/// Application directories to search, the user's own first.
///
/// `XDG_DATA_HOME` stands on its own: `HOME` only supplies the default. An
/// empty `XDG_DATA_DIRS` means "unset", not "no system directories".
#[cfg(target_os = "linux")]
fn desktop_dirs() -> Vec<std::path::PathBuf> {
    let mut dirs = Vec::new();
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .filter(|d| !d.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|h| !h.is_empty())
                .map(|home| std::path::PathBuf::from(home).join(".local/share"))
        });
    if let Some(data_home) = data_home {
        dirs.push(data_home.join("applications"));
    }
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
    /// Update banners keep their meaning (but not their details) when masked.
    update: bool,
}

/// How many banners may wait for the notifier thread.
///
/// One chat batch posts at most four banners (`notify_chat_batch` caps at three
/// threads plus a summary), so this absorbs several batches while a connect or a
/// slow daemon stalls the thread. Beyond it the newest banner is dropped: a full
/// queue already means the bus is not draining, and unbounded growth is exactly
/// what a wedged bus would cause.
#[cfg(target_os = "linux")]
const QUEUE_CAP: usize = 32;

/// Current lock state, read when a queued banner is dequeued.
///
/// The GUI masks live banners before enqueueing them, but a banner queued before
/// a lock transition still carries clear text in the channel; this state lets
/// the notifier mask it on the way out instead. Both flags live in one atomic so
/// a reader can never see a locked app with a stale hide flag.
#[cfg(target_os = "linux")]
static LOCK_STATE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
#[cfg(target_os = "linux")]
const LOCKED_BIT: u8 = 1;
#[cfg(target_os = "linux")]
const HIDE_BIT: u8 = 2;

/// Publish the current lock state to the notifier.
///
/// Called every frame so queued-banner masking stays in step with the lock
/// state and the hide-content setting (unlock, settings toggle, startup lock).
pub fn set_app_lock_state(app_locked: bool, hide_content: bool) {
    #[cfg(target_os = "linux")]
    {
        use std::sync::atomic::Ordering;
        let state = u8::from(app_locked) | (u8::from(hide_content) << 1);
        LOCK_STATE.store(state, Ordering::Relaxed);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (app_locked, hide_content);
}

/// Read [`LOCK_STATE`] as `(app_locked, hide_content)`.
#[cfg(target_os = "linux")]
fn lock_state() -> (bool, bool) {
    let state = LOCK_STATE.load(std::sync::atomic::Ordering::Relaxed);
    (state & LOCKED_BIT != 0, state & HIDE_BIT != 0)
}

/// Whether queued banner text must currently be masked.
#[cfg(target_os = "linux")]
fn lock_hides_content() -> bool {
    let (app_locked, hide_content) = lock_state();
    app_locked && hide_content
}

/// Banner text that may be shown now: masks queued content while locked.
///
/// Mirrors the live-send masking the GUI applies before [`notify`], so a banner
/// already queued when the app locked is masked too. An update banner stays
/// recognizable as an update instead of turning into a new-message notice. A
/// queued chat banner has no unread count, so its masked body is the generic one.
///
/// Public so it is covered from `tests/os_notify_desktop_entry.rs`.
pub fn queued_banner_text(
    update: bool,
    app_locked: bool,
    hide_content: bool,
    title: &str,
    body: &str,
) -> (String, String) {
    if !(app_locked && hide_content) {
        return (title.to_owned(), body.to_owned());
    }
    if update {
        return (
            "ctdozlite".to_owned(),
            "Bản cập nhật mới đã sẵn sàng".to_owned(),
        );
    }
    crate::app_lock::mask_notification_content(true, true, title, body, 0)
}

/// Banner icon that may be shown now: masked chat banners use the generic app
/// icon while update banners keep their update icon and unmasked banners keep
/// their sender avatar.
///
/// Public so it is covered from `tests/os_notify_desktop_entry.rs`.
pub fn queued_banner_icon(
    update: bool,
    app_locked: bool,
    hide_content: bool,
    icon: &str,
    fallback: &str,
) -> String {
    if app_locked && hide_content && !update {
        fallback.to_owned()
    } else {
        icon.to_owned()
    }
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
/// only an owner-shared cell fits. The critical section checks one flag and
/// `try_send`s on a bounded channel, so it never blocks the UI thread.
#[cfg(target_os = "linux")]
struct Notifier {
    tx: tokio::sync::mpsc::Sender<Banner>,
    handle: std::thread::JoinHandle<()>,
}

/// Queue a banner, spawning the notifier thread on first use.
///
/// The sender is published only once the worker owns the receiver: a failed
/// spawn leaves the slot empty so the next banner retries instead of writing
/// into a channel no thread reads. A worker that exits during startup (for
/// example when the Tokio runtime cannot be built) closes the channel; the
/// stale sender is then dropped and a later attempt replaces it. Never blocks
/// the UI thread: a full queue means the notifier is stuck (connect deadline or
/// a wedged daemon), so the newest banner is dropped via `try_send`.
#[cfg(target_os = "linux")]
fn enqueue(banner: Banner) {
    use tokio::sync::mpsc::error::TrySendError;

    let mut slot = BANNERS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if STOP.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let mut banner = banner;
    // A worker may close the channel between the check and `try_send`, so retry
    // once with a fresh worker before dropping the banner.
    for _ in 0..2 {
        if slot
            .as_ref()
            .is_some_and(|notifier| notifier.tx.is_closed())
        {
            *slot = None;
        }
        if slot.is_none() {
            let (tx, rx) = tokio::sync::mpsc::channel(QUEUE_CAP);
            match std::thread::Builder::new()
                .name("os-notify".to_owned())
                .spawn(move || notifier_loop(rx))
            {
                Ok(handle) => *slot = Some(Notifier { tx, handle }),
                Err(_) => return,
            }
        }
        let Some(notifier) = slot.as_ref() else {
            return;
        };
        match notifier.tx.try_send(banner) {
            Ok(()) | Err(TrySendError::Full(_)) => return,
            Err(TrySendError::Closed(returned)) => {
                *slot = None;
                banner = returned;
            }
        }
    }
}

/// Take the notifier, close its channel, and join it with a bounded wait.
///
/// Closing the last sender lets the loop drain what is queued, then end. The
/// wait is bounded because the notifier may sit inside a D-Bus call to a wedged
/// daemon; a detached joiner reports completion so the caller never hangs. A
/// refused joiner thread leaves the notifier detached without aborting shutdown
/// (`on_exit` still has backups to cancel and settings to save).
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
    let joiner = std::thread::Builder::new()
        .name("os-notify-join".to_owned())
        .spawn(move || {
            let _ = handle.join();
            let _ = done_tx.send(());
        });
    if joiner.is_ok() {
        let _ = done_rx.recv_timeout(timeout);
    }
}

/// Stop the notifier and wait (bounded) for it; called when the GUI exits.
///
/// The notifier owns a D-Bus connection and a thread, and GUI exit is its
/// owner's termination point.
pub fn shutdown() {
    #[cfg(target_os = "linux")]
    {
        STOP.store(true, std::sync::atomic::Ordering::Relaxed);
        stop_and_join(std::time::Duration::from_millis(500));
    }
}

/// Open the session bus with method and connect deadlines.
///
/// The outer timeout covers the socket connect and authentication handshake,
/// and dropping the future on expiry cancels the attempt without leaving a
/// helper thread behind. `method_timeout` bounds reply waits, while the call
/// timeout in [`send_banner`] bounds the send as well.
#[cfg(target_os = "linux")]
async fn connect() -> Option<zbus::Connection> {
    let builder = zbus::connection::Builder::session().ok()?;
    let builder = builder.method_timeout(DBUS_CALL_DEADLINE);
    match tokio::time::timeout(CONNECT_DEADLINE, builder.build()).await {
        Ok(Ok(conn)) => Some(conn),
        _ => None,
    }
}

/// Deadline for one D-Bus connect attempt.
///
/// A stalled socket or authentication handshake is cancelled on expiry so the
/// banner can take the `notify-send` fallback.
#[cfg(target_os = "linux")]
const CONNECT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);

/// Deadline for one D-Bus method call, covering both send and reply wait.
#[cfg(target_os = "linux")]
const DBUS_CALL_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);

/// Best-effort `notify-send` fallback for when no D-Bus connection is available.
///
/// It uses the same session bus, so it only helps when the connect failed for a
/// reason other than a missing bus; the banner then shows ungrouped. No
/// `-a ctdozlite` is passed, matching [`notify_update_detached`]: GNOME resolves
/// that name to the installed desktop file and tears the shared app source down
/// when this short-lived child exits, while the in-process D-Bus sender is the
/// grouping path. The spawned child is reaped on a helper thread so the
/// notifier never accumulates zombies; if that thread cannot start, the child
/// stays owned here and is reaped on the notifier worker instead.
#[cfg(target_os = "linux")]
fn fallback_notify_send(banner: &Banner) {
    let Ok(child) = std::process::Command::new("notify-send")
        .arg("-i")
        .arg(&banner.icon)
        .arg("--")
        .arg(&banner.title)
        .arg(&banner.body)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return;
    };
    let child = std::sync::Arc::new(std::sync::Mutex::new(Some(child)));
    let reap_child = std::sync::Arc::clone(&child);
    let reaper = std::thread::Builder::new()
        .name("os-notify-reap".to_owned())
        .spawn(move || {
            let child = reap_child
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            if let Some(mut child) = child {
                let _ = child.wait();
            }
        });
    if reaper.is_err() {
        let child = child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(mut child) = child {
            let _ = child.wait();
        }
    }
}

/// Mask a queued banner according to the lock state at dequeue time.
///
/// Returns the banner to send and whether its text was masked.
#[cfg(target_os = "linux")]
fn mask_queued_banner(banner: Banner) -> (Banner, bool) {
    let (app_locked, hide_content) = lock_state();
    let masked = app_locked && hide_content;
    let (title, body) = queued_banner_text(
        banner.update,
        app_locked,
        hide_content,
        &banner.title,
        &banner.body,
    );
    let icon = queued_banner_icon(
        banner.update,
        app_locked,
        hide_content,
        &banner.icon,
        linux_fallback_icon(),
    );
    (
        Banner {
            title,
            body,
            icon,
            update: banner.update,
        },
        masked,
    )
}

/// Owns the session-bus connection, so the busy part never runs on the UI thread.
///
/// Resolves the desktop id on this thread before the first banner so the
/// startup thread never scans the application directories. Masks each banner
/// after any (possibly slow) connect so a lock transition while waiting still
/// hides its text. A `MethodError` keeps the connection; any other error drops
/// it and reconnects on the next banner without retrying, because a lost reply
/// may already have delivered it and a resend would post a duplicate.
#[cfg(target_os = "linux")]
fn notifier_loop(mut rx: tokio::sync::mpsc::Receiver<Banner>) {
    prewarm();
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return;
    };
    runtime.block_on(async move {
        let mut conn: Option<zbus::Connection> = None;
        while let Some(banner) = rx.recv().await {
            if conn.is_none() {
                conn = connect().await;
            }
            let (banner, masked) = mask_queued_banner(banner);
            let Some(open) = conn.as_ref() else {
                fallback_notify_send(&banner);
                continue;
            };
            let mut drop_connection = false;
            match send_banner(open, &banner, 0).await {
                Ok(id) => {
                    if !masked && lock_hides_content() {
                        let (masked_banner, _) = mask_queued_banner(banner);
                        if let Err(err) = send_banner(open, &masked_banner, id).await {
                            if let Err(close_err) = close_banner(open, id).await {
                                crate::logger::log_error(
                                    "os_notify::close_notification",
                                    &close_err.to_string(),
                                );
                            }
                            if !matches!(err, zbus::Error::MethodError(..)) {
                                drop_connection = true;
                            }
                        }
                    }
                }
                Err(err) => {
                    if !matches!(err, zbus::Error::MethodError(..)) {
                        drop_connection = true;
                    }
                }
            }
            if drop_connection {
                conn = None;
            }
        }
    });
}

/// `org.freedesktop.Notifications.Notify`, carrying the desktop-entry hint.
///
/// `replaces_id` is the id of a banner to update in place (0 posts a new one);
/// the returned id is the daemon's handle for that notification. When a lock is
/// published while a call is in flight, the bubble is replaced in place with
/// the masked text instead of staying clear. The timeout bounds the whole call,
/// including sending the message, not only the reply wait.
#[cfg(target_os = "linux")]
async fn send_banner(
    conn: &zbus::Connection,
    banner: &Banner,
    replaces_id: u32,
) -> zbus::Result<u32> {
    use std::collections::HashMap;
    use zbus::zvariant::{Str, Value};

    let entry = Value::Str(Str::from(desktop_entry()));
    let mut hints: HashMap<&str, &Value<'_>> = HashMap::new();
    hints.insert("desktop-entry", &entry);
    // `notify-send -i` used to carry the avatar as the large image; the
    // D-Bus hint is what GNOME renders there (the `app_icon` argument is
    // used for theme icons, and can also hold a path). Give the hint only
    // for absolute paths: a theme name must stay in `app_icon` to resolve.
    let icon = Value::Str(Str::from(banner.icon.as_str()));
    if std::path::Path::new(&banner.icon).is_absolute() {
        hints.insert("image-path", &icon);
    }
    let reply = tokio::time::timeout(
        DBUS_CALL_DEADLINE,
        conn.call_method(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            Some("org.freedesktop.Notifications"),
            "Notify",
            &(
                "ctdozlite",
                replaces_id,
                banner.icon.as_str(),
                banner.title.as_str(),
                banner.body.as_str(),
                Vec::<&str>::new(),
                hints,
                -1i32,
            ),
        ),
    )
    .await
    .map_err(|_| {
        zbus::Error::from(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "D-Bus Notify timed out",
        ))
    })??;
    reply.body().deserialize::<u32>()
}

/// Close a notification previously posted under `id`.
#[cfg(target_os = "linux")]
async fn close_banner(conn: &zbus::Connection, id: u32) -> zbus::Result<()> {
    tokio::time::timeout(
        DBUS_CALL_DEADLINE,
        conn.call_method(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            Some("org.freedesktop.Notifications"),
            "CloseNotification",
            &(id,),
        ),
    )
    .await
    .map_err(|_| {
        zbus::Error::from(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "D-Bus CloseNotification timed out",
        ))
    })??;
    Ok(())
}

fn dispatch(title: &str, body: &str, linux_icon: &str, mac_sound: Option<&str>, update: bool) {
    let title = compact_text(title, 80);
    let body = compact_text(body, 240);
    if title.is_empty() && body.is_empty() {
        return;
    }

    #[cfg(target_os = "macos")]
    {
        let _ = (linux_icon, update);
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
        let _ = mac_sound;
        enqueue(Banner {
            title: title.clone(),
            body: body.clone(),
            icon: linux_icon.to_owned(),
            update,
        });
    }

    #[cfg(target_os = "windows")]
    {
        let _ = (linux_icon, mac_sound, update);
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
        let _ = (title, body, linux_icon, mac_sound, update);
    }
}

/// Fallback Linux icon name when no file path is available (RPM / host install).
/// Theme / desktop-entry name so the toast matches the app launcher icon.
pub const DEFAULT_CHAT_ICON: &str = "ctdozlite";

/// AppImage-bundled PNG paths under `$APPDIR` (see CI AppDir layout).
#[cfg(target_os = "linux")]
const APPIMAGE_ICON_RELS: &[&str] = &[
    "usr/share/icons/hicolor/256x256/apps/ctdozlite.png",
    "ctdozlite.png",
];

/// Prefer a real file under an AppImage mount; otherwise the theme name.
///
/// Bare AppImages do not install `ctdozlite` into the host hicolor theme, so
/// `notify-send -i ctdozlite` can fail to resolve. The Type-2 runtime sets
/// `APPDIR` to the mount that already ships these PNGs — use that path when
/// present. No `/tmp` copy.
#[cfg(target_os = "linux")]
pub fn resolve_linux_fallback_icon_in(appdir: Option<&Path>) -> String {
    if let Some(dir) = appdir {
        for rel in APPIMAGE_ICON_RELS {
            let path = dir.join(rel);
            if path.is_file() {
                let absolute = path
                    .canonicalize()
                    .or_else(|_| std::path::absolute(&path))
                    .unwrap_or(path);
                return absolute.to_string_lossy().into_owned();
            }
        }
    }
    DEFAULT_CHAT_ICON.to_string()
}

#[cfg(target_os = "linux")]
fn linux_fallback_icon() -> &'static str {
    use std::sync::OnceLock;
    static ICON: OnceLock<String> = OnceLock::new();
    ICON.get_or_init(|| {
        let appdir = std::env::var_os("APPDIR").map(std::path::PathBuf::from);
        resolve_linux_fallback_icon_in(appdir.as_deref())
    })
    .as_str()
}

#[cfg(not(target_os = "linux"))]
fn linux_fallback_icon() -> &'static str {
    DEFAULT_CHAT_ICON
}

/// Post a generic chat OS banner (no bundled sound; sound goes through
/// [`play_notification_sound`] so the settings toggle stays authoritative).
pub fn notify(title: &str, body: &str) {
    notify_with_icon(title, body, None);
}

/// Like [`notify`], but `icon` may be a local file path (preferred) or a theme
/// icon name. Empty / missing values fall back to [`linux_fallback_icon`]
/// (AppImage `$APPDIR` PNG when set, else [`DEFAULT_CHAT_ICON`]).
pub fn notify_with_icon(title: &str, body: &str, icon: Option<&str>) {
    let linux_icon = match icon.map(str::trim).filter(|s| !s.is_empty()) {
        Some(path) => path,
        None => linux_fallback_icon(),
    };
    dispatch(title, body, linux_icon, None, false);
}

/// Post the updater banner, preserving its historical `Glass` sound on macOS.
///
/// Shares the chat banner path so GNOME groups it under the app and keeps it
/// while the app runs.
pub fn notify_update(title: &str, body: &str) {
    dispatch(title, body, "software-update-available", Some("Glass"), true);
}

/// Post one updater banner that must outlive a one-shot (CLI) process.
///
/// GNOME removes a notification when its sender leaves the bus, so the
/// app-owned path cannot serve `--check-update`, which exits at once. A plain
/// `notify-send` child keeps the banner readable; grouping is irrelevant for a
/// single banner when no GUI is running. No `-a ctdozlite` is passed: GNOME
/// resolves that name to the installed desktop file and tears the shared app
/// source down when this short-lived child disconnects, while the CLI still
/// prints the update details.
#[cfg(target_os = "linux")]
pub fn notify_update_detached(title: &str, body: &str) {
    let title = compact_text(title, 80);
    let body = compact_text(body, 240);
    if title.is_empty() && body.is_empty() {
        return;
    }
    let _ = std::process::Command::new("notify-send")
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
///
/// Each entry is `(title, body, optional_linux_icon)` where the icon is a
/// cached avatar path when available.
pub fn notify_chat_batch(banners: &[(String, String, Option<String>)]) {
    if banners.is_empty() {
        return;
    }
    for (title, body, icon) in banners.iter().take(3) {
        notify_with_icon(title, body, icon.as_deref());
    }
    if banners.len() > 3 {
        notify(
            "ctdozlite",
            &format!("… và {} hội thoại khác có tin nhắn mới", banners.len() - 3),
        );
    }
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
