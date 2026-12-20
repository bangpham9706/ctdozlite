//! Desktop-entry resolution for Linux banners.
//!
//! The resolver attributes a notification to the running application by matching
//! a `.desktop` file's `Exec=` line against the AppImage/executable path, so a
//! wrong match would attribute banners to the wrong app.

#![cfg(target_os = "linux")]

use zalo_rust::os_notify::{
    decode_desktop_exec, desktop_entry, desktop_entry_exec, desktop_entry_id, exec_matches,
    queued_banner_icon, queued_banner_text, resolve_linux_desktop_entry_in,
};

const APPIMAGE_EXEC: &str =
    "env DESKTOPINTEGRATION=1 /home/bang/AppImages/ctdozlite.appimage_0_1_8-beta.appimage --gui";

#[test]
fn exec_line_matches_when_the_running_appimage_is_an_argument() {
    assert!(exec_matches(
        APPIMAGE_EXEC,
        Some("/home/bang/AppImages/ctdozlite.appimage_0_1_8-beta.appimage"),
        None
    ));
}

#[test]
fn exec_line_ignores_targets_when_every_argument_differs() {
    assert!(!exec_matches(
        APPIMAGE_EXEC,
        Some("/home/bang/AppImages/other.appimage"),
        None
    ));
    assert!(!exec_matches(APPIMAGE_EXEC, None, None));
    // Empty paths must never match, or every desktop file would claim us.
    assert!(!exec_matches(APPIMAGE_EXEC, Some(""), Some("")));
}

/// A path that is a prefix of another must not match: a substring comparison
/// attributed notifications to the wrong application.
#[test]
fn exec_line_ignores_a_prefix_path_when_it_is_not_a_whole_argument() {
    let exec = "/opt/apps/victim.appimage.long --flag";
    assert!(!exec_matches(exec, Some("/opt/apps/victim.appimage"), None));
    assert!(!exec_matches(exec, None, Some("/opt/apps/victim")));
    assert!(exec_matches(
        exec,
        Some("/opt/apps/victim.appimage.long"),
        None
    ));
}

#[test]
fn exec_line_matches_when_the_argument_is_quoted() {
    let exec = "\"/opt/apps/thing.appimage\" --gui";
    assert!(exec_matches(exec, Some("/opt/apps/thing.appimage"), None));
}

/// A path with spaces stays one argument inside its quotes.
#[test]
fn exec_line_matches_when_a_quoted_path_contains_spaces() {
    let exec = "\"/home/my apps/ctdozlite.appimage\" --gui";
    assert!(exec_matches(
        exec,
        Some("/home/my apps/ctdozlite.appimage"),
        None
    ));
    assert!(!exec_matches(
        exec,
        Some("/home/my apps/other.appimage"),
        None
    ));
}

/// A target named inside a quoted shell command is not the launched program.
#[test]
fn exec_line_ignores_a_target_inside_a_quoted_shell_command() {
    let exec = "sh -c \"echo /opt/ctdozlite.appimage\"";
    assert!(!exec_matches(exec, Some("/opt/ctdozlite.appimage"), None));
}

#[test]
fn desktop_entry_is_never_empty_when_unresolved() {
    // GNOME needs a non-empty hint; the fallback covers the unpicked case.
    assert!(!desktop_entry().is_empty());
}

/// Only the main group identifies the application: an action's `Exec=` is a
/// different command and must never be matched.
#[test]
fn exec_is_read_only_from_the_desktop_entry_group() {
    let action_only = "[Desktop Action new-window]\nExec=/opt/ctdozlite.appimage --new\n";
    assert_eq!(desktop_entry_exec(action_only), None);

    let action_first = "[Desktop Action new-window]\nExec=/opt/other\n\n[Desktop Entry]\nName=x\nExec=/opt/ctdozlite.appimage --gui\n";
    assert_eq!(
        desktop_entry_exec(action_first),
        Some("/opt/ctdozlite.appimage --gui")
    );

    let entry_without_exec =
        "[Desktop Entry]\nName=x\n[Desktop Action new-window]\nExec=/opt/other\n";
    assert_eq!(desktop_entry_exec(entry_without_exec), None);
}

/// A target passed to another program is not the launched command.
#[test]
fn exec_line_ignores_the_appimage_as_a_file_argument() {
    let opener = "/usr/bin/xdg-open /opt/ctdozlite.AppImage";
    assert!(!exec_matches(opener, Some("/opt/ctdozlite.AppImage"), None));
    // A leading `env` is transparent, including its assignments.
    let wrapped = "env DESKTOPINTEGRATION=1 /opt/ctdozlite.AppImage --gui";
    assert!(exec_matches(wrapped, Some("/opt/ctdozlite.AppImage"), None));
    let plain_env = "env /opt/ctdozlite.AppImage --gui";
    assert!(exec_matches(
        plain_env,
        Some("/opt/ctdozlite.AppImage"),
        None
    ));
    let absolute_env = "/usr/bin/env DESKTOPINTEGRATION=1 /opt/ctdozlite.AppImage";
    assert!(exec_matches(
        absolute_env,
        Some("/opt/ctdozlite.AppImage"),
        None
    ));
}

/// Whitespace around the key/value delimiter is ignored by the format.
#[test]
fn exec_entry_accepts_whitespace_around_the_equals_sign() {
    let text = "[Desktop Entry]\nExec = \"/opt/My App.AppImage\" --gui\n";
    assert_eq!(
        desktop_entry_exec(text),
        Some("\"/opt/My App.AppImage\" --gui")
    );
}

/// Desktop escapes apply before Exec quoting, so an escaped space inside
/// quotes stays one argument.
#[test]
fn desktop_escapes_decode_before_arguments_are_split() {
    assert_eq!(decode_desktop_exec(r"/opt/a\sb"), "/opt/a b");
    assert_eq!(decode_desktop_exec(r"/opt/a\\b"), "/opt/a\\b");
    assert_eq!(decode_desktop_exec(r"\$HOME"), "$HOME");
    assert_eq!(decode_desktop_exec(r"line\nnext"), "line\nnext");
    // Unknown escapes stay literal instead of losing the backslash.
    assert_eq!(decode_desktop_exec(r"a\qb"), r"a\qb");

    assert!(exec_matches(
        "\"/opt/my\\sapp/ctdozlite\" --gui",
        Some("/opt/my app/ctdozlite"),
        None
    ));
    // A `$` in the path is escaped twice: once for the string value, once for
    // Exec quoting.
    assert!(exec_matches(
        "\"/home/user/Apps\\\\$work/ctdozlite.AppImage\" --gui",
        Some("/home/user/Apps$work/ctdozlite.AppImage"),
        None
    ));
}

/// A queued banner keeps its text only when the app is unlocked or hiding is off.
#[test]
fn queued_banner_text_is_masked_only_while_locked_and_hiding() {
    assert_eq!(
        queued_banner_text(false, false, true, "Alice", "secret"),
        ("Alice".to_string(), "secret".to_string())
    );
    assert_eq!(
        queued_banner_text(false, true, false, "Alice", "secret"),
        ("Alice".to_string(), "secret".to_string())
    );
    let (title, body) = queued_banner_text(false, true, true, "Alice", "secret");
    assert_eq!(title, "ctdozlite");
    assert_eq!(body, "Bạn có tin nhắn mới");
}

/// An update banner stays recognizable as an update when masked.
#[test]
fn queued_update_banner_keeps_its_meaning_when_masked() {
    let (title, body) = queued_banner_text(
        true,
        true,
        true,
        "ctdozlite — Có bản cập nhật mới v1.2.3",
        "Chi tiết bản phát hành",
    );
    assert_eq!(title, "ctdozlite");
    assert_eq!(body, "Bản cập nhật mới đã sẵn sàng");
}

/// Masked chat banners drop the sender avatar; update and unmasked banners keep it.
#[test]
fn queued_banner_icon_masks_chat_avatar_but_keeps_update_icon() {
    assert_eq!(
        queued_banner_icon(false, true, true, "/cache/alice.png", "ctdozlite"),
        "ctdozlite"
    );
    assert_eq!(
        queued_banner_icon(true, true, true, "software-update-available", "ctdozlite"),
        "software-update-available"
    );
    assert_eq!(
        queued_banner_icon(false, false, true, "/cache/alice.png", "ctdozlite"),
        "/cache/alice.png"
    );
    assert_eq!(
        queued_banner_icon(false, true, false, "/cache/alice.png", "ctdozlite"),
        "/cache/alice.png"
    );
}

/// Top-level ids stay unchanged while nested launchers gain a hyphenated prefix.
#[test]
fn desktop_entry_id_matches_relative_path() {
    let apps = std::path::Path::new("/home/user/.local/share/applications");
    assert_eq!(
        desktop_entry_id(apps, &apps.join("ctdozlite.appimage_0_1_8-beta.desktop")),
        Some("ctdozlite.appimage_0_1_8-beta".to_string())
    );
    assert_eq!(
        desktop_entry_id(apps, &apps.join("vendor").join("client.desktop")),
        Some("vendor-client".to_string())
    );
    assert_eq!(
        desktop_entry_id(apps, &apps.join("vendor").join("deep").join("app.desktop")),
        Some("vendor-deep-app".to_string())
    );
}

/// A desktop file below a vendor directory is still found and gets its nested id.
#[test]
fn nested_desktop_launcher_is_resolved_with_hyphenated_id() {
    let root = std::env::temp_dir().join(format!(
        "ctdozlite_nested_desktop_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let apps = root.join("applications");
    let vendor = apps.join("vendor");
    std::fs::create_dir_all(&vendor).expect("vendor dir");
    std::fs::write(
        vendor.join("client.desktop"),
        "[Desktop Entry]\nExec=/opt/ctdozlite.AppImage --gui\n",
    )
    .expect("desktop file");

    let id = resolve_linux_desktop_entry_in(
        std::slice::from_ref(&apps),
        Some("/opt/ctdozlite.AppImage"),
        None,
    );
    assert_eq!(id, "vendor-client");

    let _ = std::fs::remove_dir_all(&root);
}
