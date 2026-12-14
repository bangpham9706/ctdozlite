//! Regression coverage for the Settings "Hệ thống" (system) theme mode.
//!
//! The bug: on Linux, winit never reports a window theme (X11 returns `None`,
//! Wayland only echoes an app override, and no `ThemeChanged` is emitted), so
//! `resolve_dark_mode("system", …)` fell through to `true` and the app always
//! opened dark even when the OS was light.

use eframe::egui;
use zalo_rust::gui::{resolve_dark_mode, resolve_dark_mode_with_os};
use zalo_rust::os_theme::{
    gtk_theme_name_is_dark, linux_dark_mode_for_desktop, linux_dark_mode_from_gsettings_values,
    linux_dark_mode_from_sources, normalize_gsettings_value,
};

#[test]
fn explicit_modes_force_the_theme_when_there_is_no_os_signal() {
    let ctx = egui::Context::default();
    assert!(!resolve_dark_mode("light", &ctx));
    assert!(resolve_dark_mode("dark", &ctx));
}

#[test]
fn system_mode_follows_the_theme_when_egui_reports_one() {
    let ctx = egui::Context::default();
    ctx.input_mut(|i| i.raw.system_theme = Some(egui::Theme::Light));
    assert!(!resolve_dark_mode("system", &ctx));
    ctx.input_mut(|i| i.raw.system_theme = Some(egui::Theme::Dark));
    assert!(resolve_dark_mode("system", &ctx));
}

#[test]
fn unknown_theme_mode_stays_dark_when_the_mode_is_unrecognised() {
    let ctx = egui::Context::default();
    assert!(resolve_dark_mode("", &ctx));
    assert!(resolve_dark_mode("nonsense", &ctx));
}

#[test]
fn color_scheme_decides_when_the_value_is_preferred() {
    assert_eq!(
        linux_dark_mode_from_gsettings_values(Some("'prefer-light'"), None),
        Some(false)
    );
    assert_eq!(
        linux_dark_mode_from_gsettings_values(Some("'prefer-dark'"), None),
        Some(true)
    );
}

#[test]
fn default_scheme_defers_to_the_gtk_theme_when_the_name_marks_dark() {
    assert_eq!(
        linux_dark_mode_from_gsettings_values(Some("'default'"), Some("'Adwaita'")),
        Some(false)
    );
    assert_eq!(
        linux_dark_mode_from_gsettings_values(Some("'default'"), Some("'Adwaita-dark'")),
        Some(true)
    );
}

#[test]
fn default_scheme_is_unknown_when_no_gtk_theme_is_set() {
    assert_eq!(
        linux_dark_mode_from_gsettings_values(Some("'default'"), Some("''")),
        None
    );
    assert_eq!(linux_dark_mode_from_gsettings_values(None, None), None);
}

#[test]
fn gtk_theme_is_dark_when_the_name_has_a_dark_suffix() {
    assert!(gtk_theme_name_is_dark("Adwaita-dark"));
    assert!(gtk_theme_name_is_dark("Yaru-dark"));
    assert!(gtk_theme_name_is_dark("dark"));
    assert!(!gtk_theme_name_is_dark("Adwaita"));
    assert!(!gtk_theme_name_is_dark("Yaru"));
}

/// The `GTK_THEME` variable spells variants as `Theme:variant`, not `Theme-dark`.
#[test]
fn gtk_theme_is_dark_when_the_name_has_a_colon_variant() {
    assert!(gtk_theme_name_is_dark("Adwaita:dark"));
    assert!(gtk_theme_name_is_dark("Yaru:dark"));
    assert!(gtk_theme_name_is_dark("Adwaita:Dark"));
    assert!(!gtk_theme_name_is_dark("Adwaita:light"));
    assert!(!gtk_theme_name_is_dark("Adwaita"));
    assert_eq!(
        linux_dark_mode_from_gsettings_values(Some("'default'"), Some("Adwaita:dark")),
        Some(true)
    );
}

#[test]
fn gtk_theme_env_overrides_the_desktop_when_it_is_set() {
    // An explicit per-process override wins, as it does in GTK itself.
    let light_desktop = |k: &str| (k == "color-scheme").then(|| "'prefer-light'".to_string());
    assert_eq!(
        linux_dark_mode_from_sources(light_desktop, Some("Adwaita:dark".into())),
        Some(true)
    );
    assert_eq!(
        linux_dark_mode_from_sources(light_desktop, Some("  ".into())),
        Some(false),
        "a blank override must fall through to the desktop"
    );
}

#[test]
fn desktop_settings_decide_when_the_env_is_unset() {
    let dark_desktop = |k: &str| (k == "color-scheme").then(|| "'prefer-dark'".to_string());
    assert_eq!(linux_dark_mode_from_sources(dark_desktop, None), Some(true));
}

/// A GNOME schema can be installed off GNOME, where it does not reflect the
/// active theme; only an explicit `GTK_THEME` may decide there.
#[test]
fn gnome_settings_are_ignored_when_the_desktop_is_not_gnome() {
    let light_gnome_schema = |k: &str| (k == "color-scheme").then(|| "'prefer-light'".to_string());
    assert_eq!(
        linux_dark_mode_for_desktop(Some("KDE"), Some("KDE"), light_gnome_schema, None),
        None
    );
    assert_eq!(
        linux_dark_mode_for_desktop(
            Some("KDE"),
            Some("KDE"),
            light_gnome_schema,
            Some("Adwaita:dark".into())
        ),
        Some(true)
    );
    // On GNOME the schema decides as usual.
    assert_eq!(
        linux_dark_mode_for_desktop(Some("ubuntu:GNOME"), Some("ubuntu"), light_gnome_schema, None),
        Some(false)
    );
}

#[test]
fn gtk_theme_is_used_when_gsettings_is_missing_or_empty() {
    let only_gtk = |k: &str| (k == "gtk-theme").then(|| "'Adwaita-dark'".to_string());
    assert_eq!(linux_dark_mode_from_sources(only_gtk, None), Some(true));

    let empty = |_: &str| Some(String::new());
    assert_eq!(linux_dark_mode_from_sources(empty, None), None);
}

#[test]
fn preference_is_unknown_when_the_read_fails() {
    // No gsettings binary, no env override: the caller falls back, it must not
    // pretend to know.
    assert_eq!(linux_dark_mode_from_sources(|_| None, None), None);
}

#[test]
fn colour_scheme_outranks_a_conflicting_gtk_theme_when_both_are_set() {
    assert_eq!(
        linux_dark_mode_from_gsettings_values(Some("'prefer-light'"), Some("'Adwaita-dark'")),
        Some(false)
    );
    assert_eq!(
        linux_dark_mode_from_gsettings_values(Some("'prefer-dark'"), Some("'Adwaita'")),
        Some(true)
    );
}

#[test]
fn gtk_theme_decides_when_the_colour_scheme_is_unrecognised() {
    assert_eq!(
        linux_dark_mode_from_gsettings_values(Some("'prefer-medium'"), Some("'Adwaita-dark'")),
        Some(true)
    );
    assert_eq!(
        linux_dark_mode_from_gsettings_values(Some("'prefer-medium'"), Some("'Adwaita'")),
        Some(false)
    );
}

#[test]
fn system_mode_uses_the_os_fallback_when_egui_reports_no_theme() {
    let ctx = egui::Context::default();
    ctx.input_mut(|i| i.raw.system_theme = None);

    assert!(!resolve_dark_mode_with_os("system", &ctx, || Some(false)));
    assert!(resolve_dark_mode_with_os("system", &ctx, || Some(true)));
    // Unknown preference keeps the historical dark default.
    assert!(resolve_dark_mode_with_os("system", &ctx, || None));
    // Explicit modes stay forced even when the detector would say otherwise.
    assert!(!resolve_dark_mode_with_os("light", &ctx, || Some(true)));
    assert!(resolve_dark_mode_with_os("dark", &ctx, || Some(false)));
}

/// The transition/repaint wiring and its agreement with the resolver live in
/// `tests/os_theme_watcher.rs`, which owns the process-global cache.
#[test]
fn prewarm_is_idempotent_when_called_repeatedly() {
    // A fixed mode must never start a watcher; repeated calls stay harmless.
    zalo_rust::os_theme::prewarm(false);
    zalo_rust::os_theme::prewarm(false);
}

#[test]
fn gsettings_value_is_unquoted_and_lower_cased_when_it_is_quoted() {
    assert_eq!(normalize_gsettings_value("'prefer-Dark'"), "prefer-dark");
    assert_eq!(
        normalize_gsettings_value("  \"Adwaita-Dark\"  "),
        "adwaita-dark"
    );
}
