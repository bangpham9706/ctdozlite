//! Local API token resolution: the environment wins, then a private token file.

use std::fs;
use std::path::Path;
use std::sync::Mutex;
use zalo_rust::api_mcp::McpConfig;

/// Environment variables are process-wide, so tests that change them take
/// turns instead of racing on the same key.
static ENV_LOCK: Mutex<()> = Mutex::new(());

fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Restores every touched environment variable when dropped, including on panic.
struct EnvGuard {
    saved: Vec<(&'static str, Option<String>)>,
}

impl EnvGuard {
    fn apply(pairs: &[(&'static str, Option<&str>)]) -> Self {
        let saved = pairs
            .iter()
            .map(|(key, _)| (*key, std::env::var(key).ok()))
            .collect();
        for (key, value) in pairs {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
        Self { saved }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, value) in &self.saved {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

/// Resolve the token with exactly these environment inputs, isolating the
/// process from the real user configuration for the duration of the call.
fn resolve(
    token: Option<&str>,
    file: Option<&Path>,
    xdg_config_home: Option<&Path>,
    home: Option<&Path>,
) -> Option<String> {
    let file = file.map(|path| path.to_string_lossy().into_owned());
    let xdg_config_home = xdg_config_home.map(|path| path.to_string_lossy().into_owned());
    let home = home.map(|path| path.to_string_lossy().into_owned());
    let _guard = EnvGuard::apply(&[
        ("CTDOZLITE_API_TOKEN", token),
        ("CTDOZLITE_API_TOKEN_FILE", file.as_deref()),
        ("XDG_CONFIG_HOME", xdg_config_home.as_deref()),
        ("HOME", home.as_deref()),
    ]);
    McpConfig::from_cli_and_env(&[]).expect("config").api_token
}

fn write_token(path: &Path, contents: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
    #[cfg(unix)]
    set_mode(path, 0o600);
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn api_token_precedence_and_path_resolution() {
    let _lock = env_lock();
    let root = tempfile::tempdir().unwrap();
    let config_home = root.path().join("config");
    let home = root.path().join("home");
    let default_path = config_home.join("ctdozlite").join("api_token");
    let home_path = home.join(".config").join("ctdozlite").join("api_token");
    let override_path = root.path().join("override-token");
    write_token(&default_path, b"default-token\n");
    write_token(&home_path, b"home-token\n");
    write_token(&override_path, b"override-token\n");

    // A non-empty environment token beats every file source.
    assert_eq!(
        resolve(
            Some("env-token"),
            Some(&override_path),
            Some(&config_home),
            Some(&home)
        )
        .as_deref(),
        Some("env-token")
    );
    // An empty or whitespace-only environment token is absent and falls back.
    for blank in ["", "   "] {
        assert_eq!(
            resolve(
                Some(blank),
                Some(&override_path),
                Some(&config_home),
                Some(&home)
            )
            .as_deref(),
            Some("override-token")
        );
    }
    // An explicit file path beats the default path.
    assert_eq!(
        resolve(None, Some(&override_path), Some(&config_home), Some(&home)).as_deref(),
        Some("override-token")
    );
    // An absolute XDG_CONFIG_HOME composes the default path.
    assert_eq!(
        resolve(None, None, Some(&config_home), Some(&home)).as_deref(),
        Some("default-token")
    );
    // A relative XDG_CONFIG_HOME is ignored, so HOME/.config is used.
    assert_eq!(
        resolve(None, None, Some(Path::new("relative-config")), Some(&home)).as_deref(),
        Some("home-token")
    );
    // Without HOME and with no explicit path nothing can be resolved.
    assert_eq!(resolve(None, None, None, None), None);
    // A missing file leaves the token unset (MCP stays off).
    let missing = root.path().join("absent-token");
    assert_eq!(
        resolve(None, Some(&missing), Some(&config_home), Some(&home)),
        None
    );
}

#[test]
fn api_token_file_contents_are_trimmed_and_bounded() {
    let _lock = env_lock();
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("api_token");

    // Surrounding whitespace and a trailing second line are dropped.
    write_token(&path, b"  spaced-token \r\nsecond-line\n");
    assert_eq!(
        resolve(None, Some(&path), None, None).as_deref(),
        Some("spaced-token")
    );

    // An empty or whitespace-only file is no token.
    for empty in [&b""[..], b"\n", b"  \r\n"] {
        write_token(&path, empty);
        assert_eq!(resolve(None, Some(&path), None, None), None);
    }

    // Inner whitespace means the first line is not one opaque token.
    write_token(&path, b"two words\n");
    assert_eq!(resolve(None, Some(&path), None, None), None);

    // The size bound accepts exactly 4 KiB and rejects one byte more.
    write_token(&path, &vec![b'a'; 4096]);
    assert_eq!(
        resolve(None, Some(&path), None, None).map(|t| t.len()),
        Some(4096)
    );
    write_token(&path, &vec![b'a'; 4097]);
    assert_eq!(resolve(None, Some(&path), None, None), None);
}

#[cfg(unix)]
#[test]
fn api_token_file_requires_private_ownership_and_mode() {
    let _lock = env_lock();
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("api_token");
    write_token(&path, b"file-token\n");

    set_mode(&path, 0o600);
    assert_eq!(
        resolve(None, Some(&path), None, None).as_deref(),
        Some("file-token")
    );
    // Owner read-only is still private.
    set_mode(&path, 0o400);
    assert_eq!(
        resolve(None, Some(&path), None, None).as_deref(),
        Some("file-token")
    );
    // Group or other access makes the file unusable.
    for mode in [0o644, 0o640, 0o604] {
        set_mode(&path, mode);
        assert_eq!(
            resolve(None, Some(&path), None, None),
            None,
            "mode {mode:o}"
        );
    }
    // A directory is not a token file even with private permissions.
    assert_eq!(resolve(None, Some(root.path()), None, None), None);
}

#[test]
fn api_token_never_appears_in_debug_output() {
    let mut config = McpConfig::default();
    config.api_token = Some("super-secret-token".to_string());
    let rendered = format!("{config:?}");
    assert!(!rendered.contains("super-secret-token"));
    assert!(rendered.contains("<redacted>"));
}
