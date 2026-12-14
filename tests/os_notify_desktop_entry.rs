//! Desktop-entry resolution for Linux banners.
//!
//! The resolver attributes a notification to the running application by matching
//! a `.desktop` file's `Exec=` line against the AppImage/executable path, so a
//! wrong match would attribute banners to the wrong app.

#![cfg(target_os = "linux")]

use zalo_rust::os_notify::{desktop_entry, exec_matches};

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
