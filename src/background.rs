//! OS autostart entries for the hidden (background) launch.
//!
//! Best effort: a machine without a writable config directory still runs the
//! app, it just does not start by itself at login.

#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::path::Path;

/// Flag the non-Linux autostart entry passes so the launched instance starts
/// without a window.
pub const HIDDEN_FLAG: &str = "--hidden";

/// Flag the Linux autostart entry passes so the launched instance starts as
/// the headless daemon (ADR 0005, D3).
pub const DAEMON_FLAG: &str = "--daemon";

/// Flag a handed-over GUI passes: the handing-over process is still releasing
/// the instance lock, so the GUI waits for it instead of giving up.
pub const TAKEOVER_FLAG: &str = "--takeover";

/// Window size while it is hidden, in points.
///
/// Everything sized after the window shrinks with it, so this is most of what a
/// background instance can give back.
pub const HIDDEN_WINDOW_SIZE: [f32; 2] = [1.0, 1.0];

/// Size the window takes when it is shown, in points.
pub const RESTORE_WINDOW_SIZE: [f32; 2] = [1020.0, 700.0];

/// Minimum size restored together with [`RESTORE_WINDOW_SIZE`].
pub const RESTORE_MIN_WINDOW_SIZE: [f32; 2] = [480.0, 360.0];

/// Where this process keeps its data folder, for the entry to pass back.
fn data_dir() -> String {
    std::env::current_dir()
        .map(|dir| dir.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The command line the OS should run at login.
///
/// The data folder is passed explicitly because the folder is derived from the
/// working directory on Windows, and a login launch does not inherit the one
/// the app was started from. An AppImage is started through its `.AppImage`
/// path (`APPIMAGE`): the running process is only the extracted copy in a
/// temporary directory, which is gone by the next login.
fn autostart_command() -> Vec<String> {
    let program = std::env::var("APPIMAGE")
        .ok()
        .map(|p| p.trim().to_owned())
        .filter(|p| !p.is_empty())
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .map(|p| p.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "ctdozlite".to_owned());
    let mut command = vec![program];
    // Linux autostarts as the daemon, the permanent owner in M1 (ADR 0005, D3):
    // on Wayland `--hidden` already meant the daemon, and the role flag is
    // correct on X11 too.
    #[cfg(target_os = "linux")]
    command.push(DAEMON_FLAG.to_owned());
    // macOS has no tray, and its Dock only activates the process that is already
    // running, so a hidden launch there could not be brought back by the user.
    // Windows keeps `--hidden`: the daemon role is Linux-only in M1.
    #[cfg(all(not(target_os = "linux"), not(target_os = "macos")))]
    command.push(HIDDEN_FLAG.to_owned());
    let dir = data_dir();
    if !dir.is_empty() {
        command.push("--data-dir".to_owned());
        command.push(dir);
    }
    command
}

/// The program that starts this app: the AppImage itself when running from
/// one, else this executable.
pub fn launch_program() -> String {
    std::env::var("APPIMAGE")
        .ok()
        .map(|p| p.trim().to_owned())
        .filter(|p| !p.is_empty())
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .map(|p| p.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "ctdozlite".to_owned())
}

/// Whether this process is on a Wayland session.
///
/// winit cannot hide or show a window there, so both the hidden launch and
/// close-to-tray depend on knowing this. `WAYLAND_SOCKET` counts too: winit
/// prefers Wayland when either variable is set.
#[cfg(target_os = "linux")]
pub fn on_wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some() || std::env::var_os("WAYLAND_SOCKET").is_some()
}

/// Apply the `autostart_on_boot` preference to the operating system.
///
/// # Errors
/// Returns an error when the config directory cannot be written or the Windows
/// registry value cannot be set or removed.
pub fn sync_autostart(enabled: bool) -> std::io::Result<()> {
    platform::sync(enabled)
}

/// Apply a value of the setting off the UI thread. Failures are only logged.
///
/// The setting is user-visible in the Settings screen, and writing the entry is
/// disk (or registry) work, which never runs on the UI thread.
pub fn apply_setting(enabled: bool) {
    std::thread::spawn(move || {
        if let Err(err) = sync_autostart(enabled) {
            crate::logger::log_error("background::apply_setting", &err.to_string());
        }
    });
}

// ---------------------------------------------------------------- Linux -----

/// The `~/.config/autostart/<entry>.desktop` path inside `config_home`.
#[cfg(target_os = "linux")]
pub fn autostart_entry_path(config_home: &Path) -> std::path::PathBuf {
    config_home.join("autostart").join("ctdozlite.desktop")
}

/// Quote one `Exec=` argument the way the desktop-entry spec expects.
#[cfg(target_os = "linux")]
fn exec_quote(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    for ch in arg.chars() {
        // Inside a quoted argument these four need escaping, and a literal `%`
        // must be doubled or it reads as a field code.
        if matches!(ch, '"' | '\\' | '`' | '$') {
            out.push('\\');
        } else if ch == '%' {
            out.push('%');
        }
        out.push(ch);
    }
    out.push('"');
    out
}

/// The `Exec=` value that starts `command`.
#[cfg(target_os = "linux")]
pub fn exec_line(command: &[String]) -> String {
    command
        .iter()
        .map(|arg| exec_quote(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The `.desktop` contents that run `command` at login.
#[cfg(target_os = "linux")]
pub fn desktop_entry_text(command: &[String]) -> String {
    let exec = exec_line(command);
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=ctdozlite\n\
         Comment=Chạy nền để nhận thông báo tin nhắn mới\n\
         Exec={exec}\n\
         Terminal=false\n\
         NoDisplay=true\n\
         X-GNOME-Autostart-enabled=true\n"
    )
}

/// Write `contents` to `path` through a temporary file in the same directory.
///
/// A desktop session may read the entry at any moment, so it must never see a
/// half-written file.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn write_atomic(path: &Path, contents: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("desktop.tmp");
    std::fs::write(&tmp, contents)?;
    std::fs::rename(&tmp, path)
}

/// Write or remove the autostart entry under `config_home`. Idempotent.
///
/// # Errors
/// Returns an error when the directory or the entry cannot be created, or the
/// entry cannot be removed.
#[cfg(target_os = "linux")]
pub fn sync_autostart_in(config_home: &Path, enabled: bool) -> std::io::Result<()> {
    let path = autostart_entry_path(config_home);
    if !enabled {
        return match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        };
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    write_atomic(&path, &desktop_entry_text(&autostart_command()))
}

#[cfg(target_os = "linux")]
mod platform {
    use super::sync_autostart_in;
    use std::path::{Path, PathBuf};
    /// `$XDG_CONFIG_HOME`, else `~/.config`, ignoring a relative value the way
    /// the XDG spec requires.
    fn config_home() -> Option<PathBuf> {
        if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME").filter(|d| !d.is_empty()) {
            let dir = PathBuf::from(dir);
            if dir.is_absolute() {
                return Some(dir);
            }
        }
        std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(|home| Path::new(&home).join(".config"))
    }

    pub fn sync(enabled: bool) -> std::io::Result<()> {
        match config_home() {
            // Without a home there is nowhere to autostart from; nothing to do.
            None => Ok(()),
            Some(home) => sync_autostart_in(&home, enabled),
        }
    }
}

// -------------------------------------------------------------- Windows -----

/// One Windows command line for `command`, quoting every argument.
///
/// A `HKCU\...\Run` value is parsed as a command line, so an executable path
/// with a space (`C:\Program Files\...`) must be quoted or Windows runs
/// `C:\Program.exe` instead.
pub fn windows_command_line(command: &[String]) -> String {
    command
        .iter()
        .map(|arg| format!("\"{}\"", arg.replace('"', "\\\"")))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(windows)]
mod platform {
    use super::{autostart_command, windows_command_line};
    use std::io;
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW, HKEY,
        HKEY_CURRENT_USER, KEY_SET_VALUE, REG_SZ,
    };

    /// `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    /// The value name, which is also the name the app is known by.
    const ENTRY: &str = "ctdozlite";

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Open the `Run` key for writing, creating it when `create` is set.
    fn open_run_key(create: bool) -> io::Result<HKEY> {
        let subkey = to_wide(RUN_KEY);
        let mut key: HKEY = std::ptr::null_mut();
        // SAFETY: `subkey` is a valid null-terminated UTF-16 buffer, `key` is a
        // live local, and the remaining arguments are the documented defaults.
        let rc = unsafe {
            if create {
                RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    subkey.as_ptr(),
                    0,
                    std::ptr::null(),
                    0,
                    KEY_SET_VALUE,
                    std::ptr::null(),
                    &mut key,
                    std::ptr::null_mut(),
                )
            } else {
                RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    subkey.as_ptr(),
                    0,
                    KEY_SET_VALUE,
                    &mut key,
                )
            }
        };
        if rc == ERROR_SUCCESS {
            Ok(key)
        } else {
            Err(io::Error::from_raw_os_error(rc as i32))
        }
    }

    pub fn sync(enabled: bool) -> io::Result<()> {
        let name = to_wide(ENTRY);
        let key = match open_run_key(enabled) {
            Ok(key) => key,
            // Disabling when the key was never created is success.
            Err(err) if !enabled && err.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) => {
                return Ok(())
            }
            Err(err) => return Err(err),
        };
        // SAFETY: `key` is open, `name` is a valid UTF-16 buffer.
        let rc = unsafe {
            if enabled {
                let value = to_wide(&windows_command_line(&autostart_command()));
                RegSetValueExW(
                    key,
                    name.as_ptr(),
                    0,
                    REG_SZ,
                    value.as_ptr().cast(),
                    (value.len() * std::mem::size_of::<u16>()) as u32,
                )
            } else {
                RegDeleteValueW(key, name.as_ptr())
            }
        };
        // SAFETY: `key` was returned by the open/create call above and is not used again.
        unsafe { RegCloseKey(key) };
        match rc {
            // Disabling when nothing was set is success.
            ERROR_SUCCESS => Ok(()),
            ERROR_FILE_NOT_FOUND if !enabled => Ok(()),
            other => Err(io::Error::from_raw_os_error(other as i32)),
        }
    }
}

// ---------------------------------------------------------------- macOS -----

#[cfg(target_os = "macos")]
mod platform {
    use super::autostart_command;
    use std::io;
    use std::path::{Path, PathBuf};

    fn plist_path() -> Option<PathBuf> {
        std::env::var_os("HOME").filter(|h| !h.is_empty()).map(|home| {
            Path::new(&home)
                .join("Library")
                .join("LaunchAgents")
                .join("dev.ctdozlite.plist")
        })
    }

    fn xml_escape(value: &str) -> String {
        value
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    }

    pub fn sync(enabled: bool) -> io::Result<()> {
        let Some(path) = plist_path() else {
            return Ok(());
        };
        if !enabled {
            return match std::fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(err),
            };
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let args = autostart_command()
            .iter()
            .map(|a| format!("    <string>{}</string>\n", xml_escape(a)))
            .collect::<String>();
        let plist = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <plist version=\"1.0\">\n\
             <dict>\n\
             \t<key>Label</key>\n\t<string>dev.ctdozlite</string>\n\
             \t<key>RunAtLoad</key>\n\t<true/>\n\
             \t<key>ProgramArguments</key>\n\t<array>\n{args}\t</array>\n\
             </dict>\n\
             </plist>\n"
        );
        super::write_atomic(&path, &plist)
    }
}

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
mod platform {
    pub fn sync(_enabled: bool) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    /// The Linux entry is built from `autostart_command`, so it must carry
    /// `--daemon` and not `--hidden` (ADR 0005, D3).
    #[test]
    #[cfg(target_os = "linux")]
    fn linux_autostart_command_uses_daemon_not_hidden() {
        let command = super::autostart_command();
        assert!(
            command.iter().any(|arg| arg == super::DAEMON_FLAG),
            "the Linux autostart command must use --daemon: {command:?}"
        );
        assert!(
            !command.iter().any(|arg| arg == super::HIDDEN_FLAG),
            "the Linux autostart command must not use --hidden: {command:?}"
        );
        let text = super::desktop_entry_text(&command);
        assert!(
            text.contains(super::DAEMON_FLAG),
            "the entry must use --daemon: {text}"
        );
        assert!(
            !text.contains(super::HIDDEN_FLAG),
            "the entry must not use --hidden: {text}"
        );
    }
}
