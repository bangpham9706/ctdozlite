//! Owns the process-global theme cache and callback wiring, plus the pure
//! decisions that gate the watcher.
//!
//! Only the first test touches the process globals (`CACHED_DARK`, `ON_CHANGE`,
//! `STOP`), so it runs once; the decision tests are pure and never read them.
//! The background watcher is stopped first, and the cache is driven through the
//! same `apply` function the watcher uses, so the assertions never depend on
//! the live desktop.

#![cfg(target_os = "linux")]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use eframe::egui;
use zalo_rust::gui::resolve_dark_mode;
use zalo_rust::os_theme::{
    apply_detected_os_preference, is_gnome_desktop, linux_dark_mode_from_sources,
    set_change_callback, should_keep_watching, should_watch, system_dark_mode,
};

#[test]
fn detected_preference_wakes_the_gui_once_and_drives_the_system_theme() {
    // Keep the background watcher from overwriting the cache mid-test.
    zalo_rust::os_theme::shutdown();

    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    set_change_callback(Box::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
    }));

    // unknown -> light is a change, so the GUI must be woken exactly once.
    assert!(apply_detected_os_preference(Some(false)));
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // An unchanged poll stays silent, or the UI would repaint every second.
    assert!(!apply_detected_os_preference(Some(false)));
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(system_dark_mode(), Some(false));

    let ctx = egui::Context::default();
    ctx.input_mut(|i| i.raw.system_theme = None);
    assert!(!resolve_dark_mode("system", &ctx));

    // light -> dark wakes the GUI again and flips the resolved theme.
    assert!(apply_detected_os_preference(Some(true)));
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert!(resolve_dark_mode("system", &ctx));

    // dark -> unknown still alters the cached state.
    assert!(apply_detected_os_preference(None));
}

/// The watcher is worth starting only on GNOME while the mode follows the OS.
///
/// An unknown desktop is treated like a non-GNOME one: the GNOME schema may be
/// installed without reflecting the session, so it is read once and never
/// polled (the same reasoning as `linux_dark_mode_for_desktop`).
#[test]
fn watcher_runs_only_on_gnome_while_the_system_mode_is_active() {
    assert!(should_watch(Some("GNOME"), None, true));
    assert!(should_watch(Some("ubuntu:GNOME"), Some("ubuntu"), true));
    assert!(!should_watch(Some("GNOME"), None, false));
    assert!(!should_watch(Some("KDE"), Some("KDE"), true));
    assert!(!should_watch(None, None, true));
}

#[test]
fn watcher_loop_stops_on_shutdown_or_when_the_mode_is_no_longer_system() {
    assert!(should_keep_watching(false, true));
    assert!(!should_keep_watching(false, false));
    assert!(!should_keep_watching(true, true));
    assert!(!should_keep_watching(true, false));
}

#[test]
fn gnome_detection_is_case_insensitive_and_reads_both_variables() {
    assert!(is_gnome_desktop(Some("GNOME"), None));
    assert!(is_gnome_desktop(None, Some("gnome")));
    assert!(is_gnome_desktop(Some("GNOME-Classic"), Some("gnome-xorg")));
    assert!(!is_gnome_desktop(Some("KDE"), Some("XFCE")));
    assert!(!is_gnome_desktop(None, None));
}

/// The CHANGELOG documents this order; keep it equal to the code's.
#[test]
fn linux_preference_priority_is_gtk_theme_then_colour_scheme_then_gtk_theme_setting() {
    let both_settings = |key: &str| match key {
        "color-scheme" => Some("'prefer-light'".to_string()),
        "gtk-theme" => Some("'Adwaita-dark'".to_string()),
        _ => None,
    };
    // 1. GTK_THEME wins over both GNOME keys (GTK's per-process override).
    assert_eq!(
        linux_dark_mode_from_sources(both_settings, Some("Adwaita:dark".into())),
        Some(true)
    );
    // 2. color-scheme wins over gtk-theme when the env override is unset.
    assert_eq!(
        linux_dark_mode_from_sources(both_settings, None),
        Some(false)
    );
    // 3. gtk-theme is the last resort.
    let only_gtk_theme = |key: &str| (key == "gtk-theme").then(|| "'Adwaita-dark'".to_string());
    assert_eq!(
        linux_dark_mode_from_sources(only_gtk_theme, None),
        Some(true)
    );
}
