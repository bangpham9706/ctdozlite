//! Autostart entry generation and the enable/disable round-trip.

#![cfg(target_os = "linux")]

use zalo_rust::background::{
    autostart_entry_path, desktop_entry_text, sync_autostart_in, windows_command_line,
};

fn command(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|p| (*p).to_owned()).collect()
}

#[test]
fn desktop_entry_quotes_the_program_when_the_path_contains_spaces() {
    let text = desktop_entry_text(&command(&[
        "/home/my apps/ctdozlite.appimage",
        "--hidden",
        "/home/my apps/data",
    ]));
    assert!(text.contains(
        r#"Exec="/home/my apps/ctdozlite.appimage" "--hidden" "/home/my apps/data""#
    ));
    assert!(text.contains("X-GNOME-Autostart-enabled=true"));
    assert!(text.contains("Type=Application"));
}

/// A `"` in the program path must not be able to end the Exec argument early.
#[test]
fn desktop_entry_escapes_quotes_when_the_program_path_contains_one() {
    let text = desktop_entry_text(&command(&["/odd/pa\"th/app", "--hidden"]));
    assert!(text.contains(r#"Exec="/odd/pa\"th/app" "--hidden""#));
}

/// A literal `%` reads as a field code unless it is doubled.
#[test]
fn desktop_entry_doubles_percent_signs() {
    let text = desktop_entry_text(&command(&["/odd/50%off/app", "--hidden"]));
    assert!(text.contains(r#"Exec="/odd/50%%off/app" "--hidden""#));
}

/// A `Run` value is a command line, so a path with a space has to be quoted.
#[test]
fn windows_command_line_quotes_every_argument() {
    let line = windows_command_line(&command(&[
        r"C:\Program Files\ctdozlite\ctdozlite.exe",
        "--hidden",
        r"C:\Users\Bang Pham\AppData\ctdozlite",
    ]));
    assert_eq!(
        line,
        r#""C:\Program Files\ctdozlite\ctdozlite.exe" "--hidden" "C:\Users\Bang Pham\AppData\ctdozlite""#
    );
}

#[test]
fn autostart_entry_is_written_then_removed_when_the_setting_toggles() {
    let dir = std::env::temp_dir().join(format!("ctdoz-autostart-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let path = autostart_entry_path(&dir);
    assert!(!path.exists());

    sync_autostart_in(&dir, true).expect("enable");
    assert!(path.is_file());
    let text = std::fs::read_to_string(&path).expect("read");
    assert!(text.contains("--daemon"), "the Linux entry must start as daemon (ADR 0005 D3): {text}");
    assert!(!text.contains("--hidden"), "the Linux entry must not use --hidden: {text}");
    assert!(text.contains("--data-dir"), "the entry must pin the data folder: {text}");
    assert!(text.contains("Exec=\""), "the entry must quote the program: {text}");

    // Enabling twice must not fail or duplicate anything.
    sync_autostart_in(&dir, true).expect("enable again");

    sync_autostart_in(&dir, false).expect("disable");
    assert!(!path.exists());
    // Disabling when nothing is there is success, not an error.
    sync_autostart_in(&dir, false).expect("disable again");

    let _ = std::fs::remove_dir_all(&dir);
}
