//! Desktop-entry resolution for Linux banners.
//!
//! The resolver attributes a notification to the running application by matching
//! a `.desktop` file's `Exec=` line against the AppImage/executable path, so a
//! wrong match would attribute banners to the wrong app.

#![cfg(target_os = "linux")]

use zalo_rust::os_notify::{
    decode_desktop_exec, desktop_entry, desktop_entry_exec, exec_matches, queued_banner_text,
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
    assert!(exec_matches(exec, Some("/opt/apps/victim.appimage.long"), None));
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
    assert!(!exec_matches(exec, Some("/home/my apps/other.appimage"), None));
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
}

/// A queued banner keeps its text only when the app is unlocked or hiding is off.
#[test]
fn queued_banner_text_is_masked_only_while_locked_and_hiding() {
    assert_eq!(
        queued_banner_text(false, true, "Alice", "secret"),
        ("Alice".to_string(), "secret".to_string())
    );
    assert_eq!(
        queued_banner_text(true, false, "Alice", "secret"),
        ("Alice".to_string(), "secret".to_string())
    );
    let (title, body) = queued_banner_text(true, true, "Alice", "secret");
    assert_eq!(title, "ctdozlite");
    assert_eq!(body, "Bạn có tin nhắn mới");
}
