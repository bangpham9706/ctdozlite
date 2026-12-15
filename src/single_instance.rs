//! One GUI process per data folder.
//!
//! The first GUI takes an exclusive `flock` on `ctdozlite.lock` and listens on the Unix socket
//! `ctdozlite.sock`, both in the data folder. A second launch finds the lock held, asks the
//! running GUI to show its window through the socket, and exits. The request may name a
//! conversation to open (`show|<tid>`); a bare `show` only raises the window. The TUI and
//! headless modes take no lock: they are run on purpose from a terminal, so a running GUI must
//! not stop them.
//!
//! On Windows the lock is a file opened with no share mode, so a second open fails with
//! `ERROR_SHARING_VIOLATION` while the first holds it. The show request is an auto-reset named
//! event (`Local\ctdozlite-show-<hash>`) created by the primary; the conversation travels in
//! the `ctdozlite.open-thread` mailbox file in the data folder, written before the event is
//! signaled and consumed by the primary. On other targets this module is a no-op and every
//! launch runs.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

static SHOW_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Consume any pending show request recorded for the GUI thread.
pub fn take_show_request() -> bool {
    SHOW_REQUESTED.swap(false, Ordering::AcqRel)
}

/// Normalize a conversation target from `--open-thread`, a `ctdozlite://open/<tid>` link, or
/// the Windows show mailbox. Empty and `"0"` name nothing; a value that reads as a flag or
/// breaks the request framing is rejected, so a malformed request never opens a wrong thread.
pub fn open_target(value: &str) -> Option<String> {
    let value = value.trim();
    let invalid = value.is_empty()
        || value == "0"
        || value.starts_with('-')
        || value.chars().any(|c| c.is_control() || c == '|');
    (!invalid).then(|| value.to_string())
}

/// File whose `flock` (Unix) or unshared open (Windows) marks the running GUI. The kernel
/// releases it when the holder exits or crashes, so a file left behind never blocks the next
/// launch.
pub const LOCK_FILE: &str = "ctdozlite.lock";
/// Unix socket the running GUI listens on for "show your window" requests.
pub const SOCKET_FILE: &str = "ctdozlite.sock";
/// Request a second launch sends to the running GUI. Unix only: Windows uses the show event.
#[cfg(unix)]
const SHOW_REQUEST: &[u8] = b"show\n";
/// Prefix of a request that also opens a conversation: `show|<tid>\n`.
#[cfg(unix)]
const SHOW_OPEN_PREFIX: &[u8] = b"show|";
/// Longest socket request kept; a longer one never ends in a newline and is ignored.
#[cfg(unix)]
const MAX_REQUEST_BYTES: usize = 256;
/// Mailbox file carrying the conversation across the Windows show event.
#[cfg(windows)]
const OPEN_THREAD_FILE: &str = "ctdozlite.open-thread";

/// Result of [`acquire`].
pub enum Acquired {
    /// This process is the only GUI for the folder; keep the guard alive until exit.
    Primary(InstanceGuard),
    /// Another process holds the lock.
    AlreadyRunning,
}

/// Holds the instance lock (and, on Unix, the bound show-request socket; on Windows, the show
/// event).
pub struct InstanceGuard {
    #[cfg(unix)]
    _lock: std::fs::File,
    #[cfg(unix)]
    listener: Option<std::os::unix::net::UnixListener>,
    /// `None` when the lock could not be taken and the launch failed open.
    #[cfg(windows)]
    _lock: Option<std::fs::File>,
    /// Raw `HANDLE` of the show event, stored as `usize` so the guard stays `Send`. `0` means
    /// none; it is taken by `spawn_show_listener` or closed on drop.
    #[cfg(windows)]
    show_event: usize,
    /// Mailbox the show event's conversation is read from.
    #[cfg(windows)]
    open_thread_file: std::path::PathBuf,
}

#[cfg(windows)]
impl Drop for InstanceGuard {
    fn drop(&mut self) {
        if self.show_event != 0 {
            // SAFETY: `show_event` is a handle this guard created and still owns (it is zeroed
            // once moved into the listener thread), so closing it here runs exactly once.
            unsafe { windows_sys::Win32::Foundation::CloseHandle(self.show_event as _) };
        }
    }
}

/// Try to become the only GUI process for `dir`. Never blocks.
///
/// # Errors
/// Returns an error when the lock file cannot be opened or `flock` fails for a reason other
/// than another holder. Callers should fail open and start anyway.
#[cfg(unix)]
pub fn acquire(dir: &Path) -> std::io::Result<Acquired> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;

    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(dir.join(LOCK_FILE))?;
    // SAFETY: `lock` owns a valid open descriptor for the duration of the call.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let err = std::io::Error::last_os_error();
        return if err.kind() == std::io::ErrorKind::WouldBlock {
            Ok(Acquired::AlreadyRunning)
        } else {
            Err(err)
        };
    }
    // We hold the lock, so any socket file is left over from a dead instance.
    let socket = dir.join(SOCKET_FILE);
    let _ = std::fs::remove_file(&socket);
    // Fail open: without the socket a second launch cannot raise this window, but it is still
    // refused by the lock above.
    let listener = match std::os::unix::net::UnixListener::bind(&socket) {
        Ok(listener) => Some(listener),
        Err(err) => {
            crate::logger::log_error("single_instance::acquire", &err.to_string());
            None
        }
    };
    Ok(Acquired::Primary(InstanceGuard {
        _lock: lock,
        listener,
    }))
}

/// Try to become the only GUI process for `dir`. Never blocks.
///
/// # Errors
/// Returns an error when the lock file cannot be opened for a reason other than another holder.
#[cfg(windows)]
pub fn acquire(dir: &Path) -> std::io::Result<Acquired> {
    use std::os::windows::fs::OpenOptionsExt;

    /// `ERROR_SHARING_VIOLATION`: the file is already open by the running GUI.
    const ERROR_SHARING_VIOLATION: i32 = 32;

    // share_mode(0): no other open of this file is allowed while we hold it.
    match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .open(dir.join(LOCK_FILE))
    {
        Ok(file) => {
            let mailbox = dir.join(OPEN_THREAD_FILE);
            clear_mailbox(&mailbox);
            Ok(Acquired::Primary(InstanceGuard {
                _lock: Some(file),
                show_event: create_show_event(dir),
                open_thread_file: mailbox,
            }))
        }
        Err(err) if err.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => {
            // Any process can hold the file open (antivirus, search indexer, sync tools), so the
            // lock alone does not prove a GUI is running. Only a published show event does; the
            // wait covers the gap between the primary taking the lock and creating the event.
            if show_event_exists(dir, std::time::Duration::from_millis(500)) {
                Ok(Acquired::AlreadyRunning)
            } else {
                crate::logger::log_error(
                    "single_instance::acquire",
                    "lock file held by another process; starting without the instance lock",
                );
                Ok(Acquired::Primary(InstanceGuard {
                    _lock: None,
                    show_event: 0,
                    open_thread_file: dir.join(OPEN_THREAD_FILE),
                }))
            }
        }
        Err(err) => Err(err),
    }
}

/// Open the show event of `dir` with `EVENT_MODIFY_STATE`. The caller owns the returned handle.
#[cfg(windows)]
fn open_show_event(dir: &Path) -> std::io::Result<windows_sys::Win32::Foundation::HANDLE> {
    use windows_sys::Win32::System::Threading::{OpenEventW, EVENT_MODIFY_STATE};

    let name = show_event_name(dir);
    // SAFETY: `name` is a nul-terminated UTF-16 buffer valid for the call; handle inheritance is
    // not requested.
    let handle = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) };
    if handle.is_null() {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(handle)
    }
}

/// Poll for the show event of `dir` until it appears or `wait` runs out.
#[cfg(windows)]
fn show_event_exists(dir: &Path, wait: std::time::Duration) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;

    let deadline = std::time::Instant::now() + wait;
    loop {
        if let Ok(handle) = open_show_event(dir) {
            // SAFETY: `handle` was just opened and is not used after this call.
            unsafe { CloseHandle(handle) };
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// No-op on targets without a lock: every launch is primary.
///
/// # Errors
/// Never fails.
#[cfg(not(any(unix, windows)))]
pub fn acquire(_dir: &Path) -> std::io::Result<Acquired> {
    Ok(Acquired::Primary(InstanceGuard {}))
}

/// Named auto-reset event for "show your window", scoped to `dir` so two data folders do not
/// signal each other. Fails open: `0` means no event, and a second launch then gets an error
/// from [`notify_running`].
#[cfg(windows)]
fn create_show_event(dir: &Path) -> usize {
    use windows_sys::Win32::System::Threading::CreateEventW;

    let name = show_event_name(dir);
    // SAFETY: null attributes select the default security descriptor. `name` is a nul-terminated
    // UTF-16 buffer that lives across the call. Manual-reset FALSE makes it auto-reset.
    let handle = unsafe { CreateEventW(std::ptr::null(), 0, 0, name.as_ptr()) };
    if handle.is_null() {
        crate::logger::log_error(
            "single_instance::create_show_event",
            &std::io::Error::last_os_error().to_string(),
        );
        0
    } else {
        handle as usize
    }
}

/// `Local\ctdozlite-show-<hash>` as a nul-terminated UTF-16 buffer. The hash covers the
/// canonical folder path, so every launch of the same data folder computes the same name.
#[cfg(windows)]
fn show_event_name(dir: &Path) -> Vec<u16> {
    let canonical = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    format!(
        "Local\\ctdozlite-show-{:016x}",
        fnv1a(canonical.to_string_lossy().as_bytes())
    )
    .encode_utf16()
    .chain(std::iter::once(0))
    .collect()
}

/// FNV-1a, 64-bit. Unlike `DefaultHasher`, its output is fixed across Rust releases, so an old
/// and a new build of the app agree on the event name.
#[cfg(windows)]
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Remove the show mailbox, logging (not failing) anything but a missing file.
#[cfg(windows)]
fn clear_mailbox(path: &Path) {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => crate::logger::log_error("single_instance::clear_mailbox", &err.to_string()),
    }
}

/// Publish the conversation before the show event is signaled. An empty value
/// overwrites a stale target, so a bare show never opens an old conversation.
#[cfg(windows)]
fn write_mailbox(path: &Path, thread: Option<&str>) -> std::io::Result<()> {
    std::fs::write(path, thread.unwrap_or_default().as_bytes())
}

/// Take the conversation carried by a show event: read, then delete the
/// mailbox. Invalid content is dropped.
#[cfg(windows)]
fn take_mailbox(path: &Path) -> Option<String> {
    let raw = match std::fs::read(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
        Err(err) => {
            crate::logger::log_error("single_instance::take_mailbox", &err.to_string());
            return None;
        }
    };
    clear_mailbox(path);
    let text = std::str::from_utf8(&raw).ok()?;
    open_target(text)
}

/// Ask the GUI that holds the lock for `dir` to show its window.
///
/// # Errors
/// Returns an error when the running GUI is not listening (older build, or its socket failed).
#[cfg(unix)]
pub fn notify_running(dir: &Path) -> std::io::Result<()> {
    notify_running_open(dir, None)
}

/// Ask the GUI that holds the lock for `dir` to show its window and open
/// `thread`, when `thread` is a valid conversation id.
///
/// # Errors
/// Returns an error when the running GUI is not listening (older build, or its socket failed).
#[cfg(unix)]
pub fn notify_running_open(dir: &Path, thread: Option<&str>) -> std::io::Result<()> {
    use std::io::Write;
    let mut stream = std::os::unix::net::UnixStream::connect(dir.join(SOCKET_FILE))?;
    match thread.and_then(open_target) {
        Some(thread) => {
            stream.write_all(SHOW_OPEN_PREFIX)?;
            stream.write_all(thread.as_bytes())?;
            stream.write_all(b"\n")
        }
        None => stream.write_all(SHOW_REQUEST),
    }
}

/// Signal the show event of the GUI that holds the lock for `dir`.
///
/// # Errors
/// Returns an error when the event does not exist (no running GUI, or it failed to create it).
#[cfg(windows)]
pub fn notify_running(dir: &Path) -> std::io::Result<()> {
    notify_running_open(dir, None)
}

/// Publish `thread` in the show mailbox, then signal the show event of the
/// GUI that holds the lock for `dir`.
///
/// # Errors
/// Returns an error when the event does not exist or the mailbox cannot be written.
#[cfg(windows)]
pub fn notify_running_open(dir: &Path, thread: Option<&str>) -> std::io::Result<()> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::SetEvent;

    let handle = open_show_event(dir)?;
    let target = thread.and_then(open_target);
    if let Err(err) = write_mailbox(&dir.join(OPEN_THREAD_FILE), target.as_deref()) {
        // SAFETY: `handle` was opened above and is not used after this call.
        unsafe { CloseHandle(handle) };
        return Err(err);
    }
    // SAFETY: `handle` was just opened successfully with EVENT_MODIFY_STATE.
    let result = if unsafe { SetEvent(handle) } == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    };
    // SAFETY: `handle` is the valid handle opened above and is not used after this call.
    unsafe { CloseHandle(handle) };
    result
}

/// No-op on targets without the show signal.
///
/// # Errors
/// Never fails.
#[cfg(not(any(unix, windows)))]
pub fn notify_running(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

/// No-op on targets without the show signal.
///
/// # Errors
/// Never fails.
#[cfg(not(any(unix, windows)))]
pub fn notify_running_open(_dir: &Path, _thread: Option<&str>) -> std::io::Result<()> {
    Ok(())
}

impl InstanceGuard {
    /// Serve show requests on a dedicated thread, calling `on_show` for each one. The thread
    /// blocks on `accept`, never on the UI thread (INV-3), and lives until the process exits.
    /// Requests sent before this call wait in the socket backlog.
    pub fn spawn_show_listener(&mut self, on_show: impl Fn() + Send + 'static) {
        self.spawn_show_listener_with(move |_| on_show());
    }

    /// Serve show requests, passing the conversation to open, if any, to `on_show`. The thread
    /// blocks, never on the UI thread (INV-3), and lives until the process exits.
    pub fn spawn_show_listener_with(&mut self, on_show: impl Fn(Option<String>) + Send + 'static) {
        #[cfg(unix)]
        if let Some(listener) = self.listener.take() {
            let spawned = std::thread::Builder::new()
                .name("ctdozlite-instance".into())
                .spawn(move || serve(listener, on_show));
            if let Err(err) = spawned {
                crate::logger::log_error("single_instance::spawn_show_listener", &err.to_string());
            }
        }
        #[cfg(windows)]
        if self.show_event != 0 {
            let event = std::mem::take(&mut self.show_event);
            let mailbox = std::mem::take(&mut self.open_thread_file);
            let spawned = std::thread::Builder::new()
                .name("ctdozlite-instance".into())
                .spawn(move || serve_events(event, mailbox, on_show));
            if let Err(err) = spawned {
                crate::logger::log_error("single_instance::spawn_show_listener", &err.to_string());
                // SAFETY: the thread never started, so this function still owns `event`.
                unsafe {
                    windows_sys::Win32::Foundation::CloseHandle(event as _);
                }
            }
        }
        #[cfg(not(any(unix, windows)))]
        let _ = on_show;
    }
}

/// Wait on the show event and call `on_show` for each signal, with the
/// conversation the signal carried. Exits and closes the handle when the wait
/// fails.
#[cfg(windows)]
fn serve_events(event: usize, mailbox: std::path::PathBuf, on_show: impl Fn(Option<String>)) {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{WaitForSingleObject, INFINITE};

    loop {
        // SAFETY: `event` is the handle moved into this thread by `spawn_show_listener`, which
        // zeroed its copy in the guard, so this thread is its only user until the close below.
        let status = unsafe { WaitForSingleObject(event as _, INFINITE) };
        if status != WAIT_OBJECT_0 {
            break;
        }
        on_show(take_mailbox(&mailbox));
    }
    // SAFETY: same ownership as above; no wait is pending once the loop has exited.
    unsafe { CloseHandle(event as _) };
}

/// One request read from the Unix show socket.
#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
enum ShowRequest {
    /// Raise the window only.
    Show,
    /// Raise the window and open this conversation.
    Open(String),
}

/// Decode one newline-terminated socket request. Unknown, truncated or
/// invalid payloads are ignored, so they never open a wrong conversation.
#[cfg(unix)]
fn parse_show_request(request: &[u8]) -> Option<ShowRequest> {
    let request = request.strip_suffix(b"\n")?;
    if request == b"show".as_slice() {
        return Some(ShowRequest::Show);
    }
    let raw = request.strip_prefix(SHOW_OPEN_PREFIX)?;
    let thread = std::str::from_utf8(raw).ok()?;
    open_target(thread).map(ShowRequest::Open)
}

#[cfg(unix)]
fn serve(listener: std::os::unix::net::UnixListener, on_show: impl Fn(Option<String>)) {
    use std::io::Read;
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        // A client that connects and never writes must not stall the loop.
        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(1)));
        let mut buf = [0u8; MAX_REQUEST_BYTES];
        let mut len = 0;
        while len < buf.len() {
            match stream.read(&mut buf[len..]) {
                Ok(0) | Err(_) => break,
                Ok(n) => len += n,
            }
            if buf[..len].ends_with(b"\n") {
                break;
            }
        }
        match parse_show_request(&buf[..len]) {
            Some(ShowRequest::Show) => on_show(None),
            Some(ShowRequest::Open(thread)) => on_show(Some(thread)),
            None => {}
        }
    }
}

/// GUI hook that restores the window; registered at startup so this module
/// stays independent of the GUI layer.
static SHOW_WINDOW_HANDLER: OnceLock<fn(&eframe::egui::Context)> = OnceLock::new();

/// Register the GUI's window-restore handler (called once when the GUI starts).
pub fn set_show_window_handler(handler: fn(&eframe::egui::Context)) {
    let _ = SHOW_WINDOW_HANDLER.set(handler);
}

/// Bring the GUI window back from the tray, a minimized state, or behind other windows.
pub fn show_window(ctx: &eframe::egui::Context) {
    #[cfg(windows)]
    {
        SHOW_REQUESTED.store(true, Ordering::Release);
    }
    #[cfg(not(windows))]
    if let Some(handler) = SHOW_WINDOW_HANDLER.get() {
        // Restores the window size kept while it was hidden, then shows it.
        handler(ctx);
    }
    ctx.request_repaint();
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    /// Fresh empty folder under the system temp dir; short enough for a Unix socket path.
    fn temp_dir(tag: &str) -> std::path::PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ctdz-si-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn second_acquire_is_refused_when_first_is_held() {
        let dir = temp_dir("held");
        let first = acquire(&dir).unwrap();
        assert!(matches!(first, Acquired::Primary(_)));
        // flock is per open file description, so a second open in this process conflicts
        // exactly like another process would.
        assert!(matches!(acquire(&dir).unwrap(), Acquired::AlreadyRunning));
        drop(first);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn acquire_succeeds_when_lock_and_socket_files_are_stale() {
        let dir = temp_dir("stale");
        // Leftovers of a crashed instance: the files exist, but nobody holds the lock.
        std::fs::write(dir.join(LOCK_FILE), b"").unwrap();
        std::fs::write(dir.join(SOCKET_FILE), b"").unwrap();
        let guard = acquire(&dir).unwrap();
        let Acquired::Primary(guard) = guard else {
            panic!("stale files must not block a new instance");
        };
        assert!(
            guard.listener.is_some(),
            "stale socket file must be replaced"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn acquire_succeeds_when_previous_holder_released() {
        let dir = temp_dir("released");
        let first = acquire(&dir).unwrap();
        drop(first); // Closing the descriptor is what the kernel does when the holder dies.
        assert!(matches!(acquire(&dir).unwrap(), Acquired::Primary(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn notify_running_triggers_show_when_primary_listens() {
        let dir = temp_dir("notify");
        let Acquired::Primary(mut guard) = acquire(&dir).unwrap() else {
            panic!("first acquire must be primary");
        };
        let (tx, rx) = mpsc::channel();
        guard.spawn_show_listener(move || {
            let _ = tx.send(());
        });
        assert!(matches!(acquire(&dir).unwrap(), Acquired::AlreadyRunning));
        notify_running(&dir).unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("running instance must receive the show request");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn notify_running_fails_when_nobody_listens() {
        let dir = temp_dir("silent");
        assert!(notify_running(&dir).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn notify_running_open_delivers_the_conversation() {
        let dir = temp_dir("open");
        let Acquired::Primary(mut guard) = acquire(&dir).unwrap() else {
            panic!("first acquire must be primary");
        };
        let (tx, rx) = mpsc::channel();
        guard.spawn_show_listener_with(move |thread| {
            let _ = tx.send(thread);
        });
        notify_running_open(&dir, Some("thread-42")).unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5))
                .expect("running instance must receive the open request"),
            Some("thread-42".to_string())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bare_show_delivers_no_conversation() {
        let dir = temp_dir("bare");
        let Acquired::Primary(mut guard) = acquire(&dir).unwrap() else {
            panic!("first acquire must be primary");
        };
        let (tx, rx) = mpsc::channel();
        guard.spawn_show_listener_with(move |thread| {
            let _ = tx.send(thread);
        });
        notify_running(&dir).unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5))
                .expect("running instance must receive the show request"),
            None
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_show_requests_are_ignored() {
        for bad in [
            b"show|0\n".as_slice(),
            b"show|\n".as_slice(),
            b"show|t1".as_slice(),
            b"hide\n".as_slice(),
            b"show|a|b\n".as_slice(),
            b"show|t1\njunk\n".as_slice(),
        ] {
            assert_eq!(
                parse_show_request(bad),
                None,
                "{:?}",
                String::from_utf8_lossy(bad)
            );
        }
        assert_eq!(parse_show_request(b"show\n"), Some(ShowRequest::Show));
        assert_eq!(
            parse_show_request(b"show|thread-1\n"),
            Some(ShowRequest::Open("thread-1".to_string()))
        );
    }

    #[test]
    fn open_target_rejects_values_that_name_nothing() {
        assert_eq!(open_target("thread-1"), Some("thread-1".to_string()));
        assert_eq!(open_target("  "), None);
        assert_eq!(open_target("0"), None);
        assert_eq!(open_target("--gui"), None);
        assert_eq!(open_target("a|b"), None);
        assert_eq!(open_target("a\u{0}b"), None);
    }
}
