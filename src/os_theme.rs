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
/// `Context::request_repaint`, which keeps this module free of UI types.
pub fn set_change_callback(callback: Box<dyn Fn() + Send + Sync>) {
    // A poisoned lock still holds a usable slot, so recover it: dropping the
    // callback silently would lose every repaint that follows a watcher panic.
    let mut slot = ON_CHANGE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *slot = Some(Arc::from(callback));
}

#[cfg(any(target_os = "linux", test))]
fn notify_change() {
    // Copy the `Arc` out and drop the guard first: the callback takes egui's own
    // locks, and holding ours across it would invite a deadlock.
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
/// Never blocks the caller: the first call starts the watcher, which does the
/// query off-thread and then refreshes it every second, waking the GUI when the
/// value changes. Returns the cached value, initially `None`.
pub fn system_dark_mode() -> Option<bool> {
    #[cfg(target_os = "linux")]
    {
        ensure_linux_watcher();
    }
    decode(CACHED_DARK.load(Ordering::Relaxed))
}

/// Start the watcher before the first frame is drawn.
///
/// The window is mapped before the app is constructed, so starting the watcher
/// here gives the first `gsettings` query time to land while the window is still
/// being created. Without it the first frame can briefly show the unknown
/// fallback (dark) on a light desktop. Never blocks: it only spawns a thread.
pub fn prewarm() {
    #[cfg(target_os = "linux")]
    ensure_linux_watcher();
}

/// Ask the watcher to stop; called when the GUI exits.
pub fn shutdown() {
    STOP.store(true, Ordering::Relaxed);
}

#[cfg(target_os = "linux")]
fn ensure_linux_watcher() {
    use std::sync::Once;
    use std::time::Duration;

    static START: Once = Once::new();
    START.call_once(|| {
        // Query on the watcher thread, never on the caller's: the caller is the
        // GUI thread, and `gsettings` spawns subprocesses. The first frame may
        // therefore see `None`; the change notification repaints as soon as the
        // real preference lands, so nothing blocks the UI.
        std::thread::spawn(|| {
            while !STOP.load(Ordering::Relaxed) {
                // A failed read must not erase a known preference: storing
                // "unknown" would wake the UI and flip a light desktop to the
                // dark fallback for a second.
                if let Some(dark) = query_linux_os_dark_mode() {
                    apply_detected_os_preference(Some(dark));
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        });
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
/// `default` the decision follows the `gtk-theme` name, whose dark variant is
/// marked by a `-dark` suffix or a `:dark` variant. Returns `None` when neither
/// value decides the preference (for example when the schema is unavailable).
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
        // "default" and "" mean "no preference"; an unrecognised value is
        // treated the same way rather than discarding a decisive gtk-theme.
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

/// Strip the quotes gsettings prints around string values, keeping case.
fn gsettings_unquote(value: &str) -> String {
    value.trim().trim_matches('\'').trim_matches('"').to_owned()
}

/// Export the desktop cursor theme for X11 clients.
///
/// The GUI runs through XWayland when X11 is reachable, and the Xcursor
/// library there does not see GNOME's settings: without `XCURSOR_THEME` and
/// `XCURSOR_SIZE` the pointer falls back to the tiny black default. Paths are
/// exported too, because the user's cursor theme lives under
/// `~/.local/share/icons`, which older libXcursor does not search.
#[cfg(target_os = "linux")]
pub fn apply_cursor_env() {
    if std::env::var_os("XCURSOR_THEME").is_none() {
        let theme = gsettings_get("cursor-theme")
            .map(|value| gsettings_unquote(&value))
            .filter(|theme| !theme.is_empty());
        if let Some(theme) = theme {
            std::env::set_var("XCURSOR_THEME", theme);
        }
    }
    if std::env::var_os("XCURSOR_SIZE").is_none() {
        let size = gsettings_get("cursor-size")
            .filter(|value| !value.is_empty() && value.chars().all(|c| c.is_ascii_digit()));
        if let Some(size) = size {
            std::env::set_var("XCURSOR_SIZE", size);
        }
    }
    if std::env::var_os("XCURSOR_PATH").is_none() {
        let mut paths = vec!["/usr/share/icons".to_owned()];
        if let Some(home) = std::env::var_os("HOME") {
            let home = home.to_string_lossy();
            paths.push(format!("{home}/.local/share/icons"));
            paths.push(format!("{home}/.icons"));
        }
        std::env::set_var("XCURSOR_PATH", paths.join(":"));
    }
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
    // Only fetch gtk-theme when color-scheme does not already decide the value.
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
    let on_gnome = [xdg_current_desktop, xdg_session_desktop]
        .into_iter()
        .flatten()
        .any(|value| value.to_ascii_lowercase().contains("gnome"));
    if !on_gnome {
        return gtk_theme_env
            .as_deref()
            .map(str::trim)
            .filter(|theme| !theme.is_empty())
            .map(gtk_theme_name_is_dark);
    }
    linux_dark_mode_from_sources(get, gtk_theme_env)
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

