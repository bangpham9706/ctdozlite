//! Operating-system light/dark preference for the GUI theme.
//!
//! Linux winit never sets `system_theme` (X11 returns `None`, Wayland echoes only
//! an app override, no `ThemeChanged`), so "system" reads the desktop settings
//! here; [`system_dark_mode`] only touches a cache warmed off the UI thread.

use std::sync::atomic::{AtomicBool, AtomicI8, Ordering};
use std::sync::{Arc, Mutex};

/// Latest OS preference: `-1` unknown, `0` light, `1` dark.
static CACHED_DARK: AtomicI8 = AtomicI8::new(-1);

/// Invoked when the watcher observes a *different* preference. An idle window
/// draws no frames, so without this wake-up the palette would only catch up on
/// the next unrelated input.
///
/// A lock, not a channel: the watcher is detached from the UI thread and only
/// ever replaces or copies one closure. The critical section copies an `Arc` and
/// does no I/O, so it cannot make another thread wait.
static ON_CHANGE: Mutex<Option<Arc<dyn Fn() + Send + Sync>>> = Mutex::new(None);

/// Set when the GUI exits, so the watcher stops instead of outliving it.
static STOP: AtomicBool = AtomicBool::new(false);

/// Whether the theme setting currently follows the OS. The watcher queries the
/// desktop only while this holds: a fixed "light"/"dark" choice must not spawn
/// a `gsettings` process every second.
static SYSTEM_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Guards the watcher thread against a double start when the mode is
/// re-enabled while the previous thread is still winding down.
#[cfg(target_os = "linux")]
static WATCHER_RUNNING: AtomicBool = AtomicBool::new(false);

#[cfg(any(target_os = "linux", test))]
fn encode(value: Option<bool>) -> i8 {
    match value {
        Some(true) => 1,
        Some(false) => 0,
        None => -1,
    }
}

fn decode(raw: i8) -> Option<bool> {
    match raw {
        1 => Some(true),
        0 => Some(false),
        _ => None,
    }
}

/// Store a freshly detected preference, reporting whether it actually changed.
#[cfg(any(target_os = "linux", test))]
fn store(value: Option<bool>) -> bool {
    let next = encode(value);
    CACHED_DARK.swap(next, Ordering::Relaxed) != next
}

/// Apply a freshly detected preference, waking the UI when it changed.
///
/// The watcher calls this once per poll; the returned bool is its "did it
/// change" answer, so an unchanged poll stays silent. Public so the transition
/// and repaint wiring is covered from `tests/os_theme_watcher.rs` without a
/// desktop session.
#[cfg(target_os = "linux")]
pub fn apply_detected_os_preference(dark: Option<bool>) -> bool {
    let changed = store(dark);
    if changed {
        notify_change();
    }
    changed
}

/// Register the callback that wakes the UI when the OS preference changes.
///
/// Call once the egui context exists; the GUI passes a closure that calls
/// `Context::request_repaint`, which keeps this module free of UI types. A
/// poisoned lock still holds a usable slot, so recover it: dropping the callback
/// silently would lose every repaint that follows a watcher panic.
pub fn set_change_callback(callback: Box<dyn Fn() + Send + Sync>) {
    let mut slot = ON_CHANGE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *slot = Some(Arc::from(callback));
}

/// Copy the callback `Arc` out and drop the guard before invoking it: the
/// callback takes egui's own locks, so holding ours across it invites a deadlock.
#[cfg(any(target_os = "linux", test))]
fn notify_change() {
    let callback = ON_CHANGE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
        .cloned();
    if let Some(callback) = callback {
        callback();
    }
}

/// Return the OS dark-mode preference, or `None` while it is still unknown.
///
/// Never blocks the caller: while the theme setting is "system" a background
/// watcher refreshes the value every second (GNOME only; elsewhere the
/// environment cannot change mid-process), waking the GUI when it changes.
/// Fixed light/dark modes never start it. Returns the cached value.
pub fn system_dark_mode() -> Option<bool> {
    #[cfg(target_os = "linux")]
    {
        ensure_linux_watcher();
    }
    decode(CACHED_DARK.load(Ordering::Relaxed))
}

/// Start OS-theme tracking before the first frame is drawn, if needed.
///
/// The window is mapped before the app is constructed, so starting here gives
/// the first query time to land while the window is still being created.
/// Without it the first frame can briefly show the unknown fallback (dark) on a
/// light desktop. A fixed light/dark mode passes `false` and spawns nothing.
pub fn prewarm(system_active: bool) {
    set_system_active(system_active);
}

/// Enable or disable OS-theme tracking for the current theme setting.
///
/// Only "system" needs it: "light"/"dark" are forced, so polling the desktop
/// would waste CPU and spawn a `gsettings` process every second. On GNOME the
/// interface schema can change while the app runs, so a watcher follows it;
/// elsewhere the environment is fixed for the process lifetime, so a single
/// read is enough.
pub fn set_system_active(system_active: bool) {
    #[cfg(target_os = "linux")]
    let was_active = SYSTEM_ACTIVE.swap(system_active, Ordering::SeqCst);
    #[cfg(not(target_os = "linux"))]
    SYSTEM_ACTIVE.store(system_active, Ordering::SeqCst);
    #[cfg(target_os = "linux")]
    if system_active && !was_active {
        if on_gnome_session() {
            ensure_linux_watcher();
        } else if let Some(dark) = query_linux_os_dark_mode() {
            apply_detected_os_preference(Some(dark));
        }
    }
}

/// Ask the watcher to stop; called when the GUI exits.
pub fn shutdown() {
    STOP.store(true, Ordering::Relaxed);
}

/// Spawn the GNOME watcher thread if the mode is active and it is not running.
///
/// Queries run on the watcher thread, never the caller's, because the caller is
/// the GUI thread and `gsettings` spawns subprocesses. A failed read must not
/// erase a known preference: storing "unknown" would wake the UI and flip a
/// light desktop to the dark fallback for a second. An activation that raced
/// with the exit below saw the flag still set and did not spawn, so restart
/// here when the setting is active again.
#[cfg(target_os = "linux")]
fn ensure_linux_watcher() {
    use std::time::Duration;

    if STOP.load(Ordering::Relaxed) || WATCHER_RUNNING.load(Ordering::Relaxed) {
        return;
    }
    let system_active = SYSTEM_ACTIVE.load(Ordering::Relaxed);
    if !system_active {
        return;
    }
    if !should_watch(
        std::env::var("XDG_CURRENT_DESKTOP").ok().as_deref(),
        std::env::var("XDG_SESSION_DESKTOP").ok().as_deref(),
        system_active,
    ) {
        return;
    }
    if WATCHER_RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(|| {
        while should_keep_watching(
            STOP.load(Ordering::Relaxed),
            SYSTEM_ACTIVE.load(Ordering::Relaxed),
        ) {
            if let Some(dark) = query_linux_os_dark_mode() {
                apply_detected_os_preference(Some(dark));
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        WATCHER_RUNNING.store(false, Ordering::SeqCst);
        ensure_linux_watcher();
    });
}

/// Strip gsettings quoting/whitespace and lower-case a raw GVariant string.
pub fn normalize_gsettings_value(value: &str) -> String {
    value
        .trim()
        .trim_matches(|c| c == '\'' || c == '"')
        .trim()
        .to_ascii_lowercase()
}

/// Whether a GTK theme name denotes its dark variant.
///
/// Covers both spellings GTK accepts: the `-dark` suffix used by theme
/// directories (`Adwaita-dark`) and the `Theme:variant` form used by the
/// `GTK_THEME` environment variable (`Adwaita:dark`).
pub fn gtk_theme_name_is_dark(theme: &str) -> bool {
    let normalized = normalize_gsettings_value(theme);
    if normalized == "dark" || normalized.ends_with("-dark") {
        return true;
    }
    normalized
        .rsplit_once(':')
        .is_some_and(|(_, variant)| variant.trim() == "dark")
}

/// Map GNOME `org.gnome.desktop.interface` values to a dark-mode decision.
///
/// `color-scheme` is `prefer-dark`, `prefer-light`, or `default`. When it is
/// `default` or empty the decision follows the `gtk-theme` name, whose dark
/// variant is marked by a `-dark` suffix or a `:dark` variant. Returns `None`
/// when neither value decides the preference (for example when the schema is
/// unavailable).
pub fn linux_dark_mode_from_gsettings_values(
    color_scheme: Option<&str>,
    gtk_theme: Option<&str>,
) -> Option<bool> {
    let scheme = color_scheme
        .map(normalize_gsettings_value)
        .unwrap_or_default();
    match scheme.as_str() {
        "prefer-dark" => Some(true),
        "prefer-light" => Some(false),
        _ => match gtk_theme.map(normalize_gsettings_value) {
            Some(theme) if !theme.is_empty() => Some(gtk_theme_name_is_dark(&theme)),
            _ => None,
        },
    }
}

#[cfg(target_os = "linux")]
fn gsettings_get(key: &str) -> Option<String> {
    let output = std::process::Command::new("gsettings")
        .args(["get", "org.gnome.desktop.interface", key])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout)
        .ok()
        .map(|s| s.trim().to_owned())
}

/// Resolve the OS preference from injected sources: `get` reads a
/// `org.gnome.desktop.interface` key, `gtk_theme_env` is the `GTK_THEME` value.
///
/// Precedence: an explicit `GTK_THEME` wins (GTK itself gives it priority over
/// the desktop settings), then `color-scheme`, then `gtk-theme`. Split out of
/// [`query_linux_os_dark_mode`] so every failure mode — no `gsettings` binary, a
/// failed read, empty output — is testable without a desktop session.
pub fn linux_dark_mode_from_sources(
    get: impl Fn(&str) -> Option<String>,
    gtk_theme_env: Option<String>,
) -> Option<bool> {
    if let Some(theme) = gtk_theme_env
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        return Some(gtk_theme_name_is_dark(theme));
    }
    let color_scheme = get("color-scheme");
    let needs_gtk_theme = !matches!(
        color_scheme
            .as_deref()
            .map(normalize_gsettings_value)
            .unwrap_or_default()
            .as_str(),
        "prefer-dark" | "prefer-light"
    );
    let gtk_theme = if needs_gtk_theme {
        get("gtk-theme")
    } else {
        None
    };
    linux_dark_mode_from_gsettings_values(color_scheme.as_deref(), gtk_theme.as_deref())
}

/// Whether one of the XDG desktop variables names GNOME.
///
/// Case-insensitive: sessions spell it `GNOME`, `gnome`, or `ubuntu:GNOME`.
pub fn is_gnome_desktop(
    xdg_current_desktop: Option<&str>,
    xdg_session_desktop: Option<&str>,
) -> bool {
    [xdg_current_desktop, xdg_session_desktop]
        .into_iter()
        .flatten()
        .any(|value| value.to_ascii_lowercase().contains("gnome"))
}

/// Whether the OS-theme watcher should run.
///
/// GNOME is the only desktop tracked here (its interface schema changes while
/// the app runs), and only the "system" theme mode reads it: fixed light/dark
/// modes never poll.
pub fn should_watch(
    xdg_current_desktop: Option<&str>,
    xdg_session_desktop: Option<&str>,
    system_active: bool,
) -> bool {
    system_active && is_gnome_desktop(xdg_current_desktop, xdg_session_desktop)
}

/// Loop condition for the watcher thread: stop at shutdown or as soon as the
/// theme setting no longer follows the OS.
pub fn should_keep_watching(stop: bool, system_active: bool) -> bool {
    !stop && system_active
}

/// Resolve the OS preference for a known desktop.
///
/// The GNOME schema can be installed on KDE or XFCE, where its values do not
/// reflect the active theme, so its presence alone must not decide: off GNOME
/// only an explicit `GTK_THEME` is trusted, and everything else stays unknown
/// (the caller's dark fallback, as before the GNOME detection was added).
pub fn linux_dark_mode_for_desktop(
    xdg_current_desktop: Option<&str>,
    xdg_session_desktop: Option<&str>,
    get: impl Fn(&str) -> Option<String>,
    gtk_theme_env: Option<String>,
) -> Option<bool> {
    if !is_gnome_desktop(xdg_current_desktop, xdg_session_desktop) {
        return gtk_theme_env
            .as_deref()
            .map(str::trim)
            .filter(|theme| !theme.is_empty())
            .map(gtk_theme_name_is_dark);
    }
    linux_dark_mode_from_sources(get, gtk_theme_env)
}

#[cfg(target_os = "linux")]
fn on_gnome_session() -> bool {
    is_gnome_desktop(
        std::env::var("XDG_CURRENT_DESKTOP").ok().as_deref(),
        std::env::var("XDG_SESSION_DESKTOP").ok().as_deref(),
    )
}

#[cfg(target_os = "linux")]
fn query_linux_os_dark_mode() -> Option<bool> {
    linux_dark_mode_for_desktop(
        std::env::var("XDG_CURRENT_DESKTOP").ok().as_deref(),
        std::env::var("XDG_SESSION_DESKTOP").ok().as_deref(),
        gsettings_get,
        std::env::var("GTK_THEME").ok(),
    )
}
