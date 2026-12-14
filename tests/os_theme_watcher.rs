//! Owns the process-global theme cache and callback wiring.
//!
//! One test, one process: `CACHED_DARK` and `ON_CHANGE` are process wide, so a
//! second test here would race the first. The background watcher is stopped
//! first, and the cache is driven through the same `apply` function the watcher
//! uses, so the assertions never depend on the live desktop.

#![cfg(target_os = "linux")]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use eframe::egui;
use zalo_rust::gui::resolve_dark_mode;
use zalo_rust::os_theme::{apply_detected_os_preference, set_change_callback, system_dark_mode};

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
