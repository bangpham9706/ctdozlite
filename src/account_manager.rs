//! Multi-account management for ctdozlite.
//!
//! Stores isolated account sessions, thread caches, and history databases in `accounts/<uin>.*`.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AccountProfile {
    pub uin: String,
    /// Human-readable label: profile name, else phone number, else a generic label.
    /// Never the raw account id.
    pub display_name: String,
    /// Phone number of the account, empty when unknown.
    pub phone: String,
    pub avatar: Option<String>,
    pub last_active_ts: i64,
    pub is_current: bool,
}

impl AccountProfile {
    /// Secondary line under the label: the phone number when it adds information,
    /// otherwise the account id.
    pub fn subtitle(&self) -> String {
        if !self.phone.is_empty() && self.phone != self.display_name {
            self.phone.clone()
        } else {
            format!("ID: {}", self.uin)
        }
    }
}

/// Label shown for an account that has neither a profile name nor a phone number.
const UNNAMED_ACCOUNT_LABEL: &str = "Tài khoản Zalo";

/// Pick the label of a saved account: profile name, else phone number, else a generic
/// label. A name that merely repeats the account id counts as missing.
pub fn account_label(uin: &str, display_name: &str, phone: &str) -> String {
    let name = display_name.trim();
    if !name.is_empty() && name != uin {
        return name.to_string();
    }
    let phone = phone.trim();
    if !phone.is_empty() {
        return phone.to_string();
    }
    UNNAMED_ACCOUNT_LABEL.to_string()
}

pub fn accounts_dir() -> PathBuf {
    PathBuf::from("accounts")
}

/// Return the accounts directory inside `data_dir`.
fn accounts_dir_in(data_dir: &Path) -> PathBuf {
    data_dir.join("accounts")
}

/// Return the isolated session snapshot file path (`<data_dir>/accounts/<uin>.json`).
fn session_snapshot_path_in(data_dir: &Path, uin: &str) -> PathBuf {
    accounts_dir_in(data_dir).join(format!("{uin}.json"))
}

/// Return the isolated threads snapshot file path (`<data_dir>/accounts/<uin>_threads.json`).
fn threads_snapshot_path_in(data_dir: &Path, uin: &str) -> PathBuf {
    accounts_dir_in(data_dir).join(format!("{uin}_threads.json"))
}

/// Copy the live `session.json` under `data_dir` over the snapshot of `uin` without taking
/// [`CREDENTIAL_WIPE_LOCK`]; callers must already hold it.
fn refresh_session_snapshot_unlocked(data_dir: &Path, uin: &str) -> Result<bool> {
    if !is_safe_uin(uin) {
        return Ok(false);
    }
    let live = data_dir.join("session.json");
    let snapshot = session_snapshot_path_in(data_dir, uin);
    let modified = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    let Some(live_ts) = modified(&live) else {
        return Ok(false);
    };
    if modified(&snapshot).is_some_and(|snap_ts| snap_ts >= live_ts) {
        return Ok(false);
    }
    let raw = std::fs::read_to_string(&live)?;
    let opened = crate::session_vault::open_session_json(&raw)?;
    let owner = serde_json::from_str::<serde_json::Value>(opened.plaintext.as_str())
        .ok()
        .and_then(|v| {
            v.pointer("/login/uin")
                .and_then(|u| u.as_str())
                .map(str::to_string)
        });
    if owner.as_deref() != Some(uin) {
        return Ok(false);
    }
    std::fs::create_dir_all(accounts_dir_in(data_dir))?;
    let out_bytes = if opened.was_legacy_plaintext {
        crate::session_vault::seal_session_json(opened.plaintext.as_bytes())?
    } else {
        raw.into_bytes()
    };
    crate::data_dir::write_private_atomic(&snapshot, &out_bytes)?;
    Ok(true)
}

/// Copy the live `session.json` over the snapshot of `uin` when it is newer.
///
/// The profile name, avatar and phone number are filled in after login, so a snapshot
/// taken earlier would keep labelling the account by its id. Returns `true` when the
/// snapshot was (re)written.
///
/// # Errors
/// Returns an error when the live session cannot be read or the snapshot cannot be written.
pub fn refresh_session_snapshot(uin: &str) -> Result<bool> {
    let _wipe_guard = lock_credential_wipe();
    refresh_session_snapshot_unlocked(Path::new("."), uin)
}

/// Legacy shared image cache, still used while no account is signed in.
const SHARED_MEDIA_CACHE_DIR: &str = "stickers_cache";

/// Active account id for the media cache: written by worker tasks and read by
/// the UI when it paints avatars, so the critical section only clones or
/// replaces one short string.
static ACTIVE_UIN: std::sync::RwLock<String> = std::sync::RwLock::new(String::new());
static ACCOUNT_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
static CREDENTIAL_WIPE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static CREDENTIAL_WIPE_EPOCH: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static LOCAL_DATA_LIFECYCLE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
const LOCAL_DATA_LIFECYCLE_LOCK_FILE: &str = "_history.lifecycle.lock";
const LOCAL_DATA_WIPE_EPOCH_FILE: &str = "_history.lifecycle";

/// Serializes unit tests that mutate the process-global active account pair.
#[cfg(test)]
pub(crate) static ACTIVE_ACCOUNT_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Lock account-owned SQLite access against a local history wipe in this and other processes.
pub struct LocalDataLifecycleGuard {
    _thread_guard: std::sync::MutexGuard<'static, ()>,
    _process_guard: std::fs::File,
}

/// Acquire the stable per-account process lock before any scoped SQLite operation.
///
/// # Errors
/// Returns an error for unsafe account IDs or an unavailable lock file.
pub fn lock_local_data_lifecycle(uin: &str) -> Result<LocalDataLifecycleGuard> {
    lock_local_data_lifecycle_in(Path::new("."), uin)
}

fn lock_local_data_lifecycle_in(
    data_dir: &Path,
    uin: &str,
) -> Result<LocalDataLifecycleGuard> {
    anyhow::ensure!(
        is_safe_uin(uin),
        "mã tài khoản không hợp lệ cho vòng đời dữ liệu cục bộ"
    );
    let thread_guard = LOCAL_DATA_LIFECYCLE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let dir = accounts_dir_in(data_dir);
    std::fs::create_dir_all(&dir)?;
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join(format!("{uin}{LOCAL_DATA_LIFECYCLE_LOCK_FILE}")))?;
    lock_file.lock()?;
    Ok(LocalDataLifecycleGuard {
        _thread_guard: thread_guard,
        _process_guard: lock_file,
    })
}

/// Capture the account lifecycle generation used to invalidate delayed account-data work.
///
/// Odd values mean a wipe is in progress (or crashed mid-wipe), even values mean the
/// account data is settled. An unsafe or unknown account reads as `0`.
pub fn local_data_wipe_epoch(uin: &str) -> u64 {
    local_data_wipe_epoch_in(Path::new("."), uin)
}

fn local_data_wipe_epoch_in(data_dir: &Path, uin: &str) -> u64 {
    if !is_safe_uin(uin) {
        return 0;
    }
    match std::fs::read_to_string(
        accounts_dir_in(data_dir).join(format!("{uin}{LOCAL_DATA_WIPE_EPOCH_FILE}")),
    ) {
        Ok(value) => value.trim().parse().unwrap_or(1),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
        Err(_) => 1,
    }
}

fn bump_local_data_wipe_epoch(data_dir: &Path, uin: &str, wiping: bool) -> Result<()> {
    let current = local_data_wipe_epoch_in(data_dir, uin);
    let mut next = current.wrapping_add(1);
    if (next & 1 != 0) != wiping {
        next = next.wrapping_add(1);
    }
    crate::data_dir::write_private_atomic(
        &accounts_dir_in(data_dir).join(format!("{uin}{LOCAL_DATA_WIPE_EPOCH_FILE}")),
        next.to_string().as_bytes(),
    )?;
    Ok(())
}

/// Serialize a history wipe with account-owned SQLite operations and invalidate delayed work.
pub struct LocalDataWipeGuard {
    _guard: LocalDataLifecycleGuard,
    uin: String,
    data_dir: PathBuf,
}

/// Serialize an account history wipe across threads and processes.
///
/// # Errors
/// Returns an error when the lifecycle lock or generation cannot be persisted.
pub fn begin_local_data_wipe(uin: &str) -> Result<LocalDataWipeGuard> {
    begin_local_data_wipe_in(Path::new("."), uin)
}

fn begin_local_data_wipe_in(data_dir: &Path, uin: &str) -> Result<LocalDataWipeGuard> {
    let guard = lock_local_data_lifecycle_in(data_dir, uin)?;
    bump_local_data_wipe_epoch(data_dir, uin, true)?;
    Ok(LocalDataWipeGuard {
        _guard: guard,
        uin: uin.to_string(),
        data_dir: data_dir.to_path_buf(),
    })
}

impl Drop for LocalDataWipeGuard {
    fn drop(&mut self) {
        if let Err(error) = bump_local_data_wipe_epoch(&self.data_dir, &self.uin, false) {
            eprintln!(
                "could not finish local data generation for {}: {error}",
                self.uin
            );
        }
    }
}

/// Finish a local-data wipe that a crash interrupted.
///
/// A wipe stores an odd generation before deleting files and an even one after.
/// An odd generation at startup therefore means the previous process died
/// mid-wipe: under the lifecycle lock (so nothing can recreate the files) the
/// remaining account data files are removed and the generation is settled back
/// to even. Returns whether an interrupted wipe was completed.
///
/// # Errors
/// Returns an error when the lifecycle lock or a file removal fails; the
/// generation stays odd so the next startup retries instead of resurrecting data.
pub fn finalize_interrupted_local_data_wipe(uin: &str) -> Result<bool> {
    finalize_interrupted_local_data_wipe_in(Path::new("."), uin)
}

fn finalize_interrupted_local_data_wipe_in(data_dir: &Path, uin: &str) -> Result<bool> {
    if !is_safe_uin(uin) {
        return Ok(false);
    }
    let _guard = lock_local_data_lifecycle_in(data_dir, uin)?;
    if local_data_wipe_epoch_in(data_dir, uin) & 1 == 0 {
        return Ok(false);
    }
    let db = accounts_dir_in(data_dir).join(format!("{uin}_history.db"));
    let mut paths = vec![
        threads_snapshot_path_in(data_dir, uin),
        threads_snapshot_path_in(data_dir, uin).with_extension(STARTUP_SNAPSHOT_EXTENSION),
    ];
    for suffix in ["", "-wal", "-shm"] {
        paths.push(PathBuf::from(format!("{}{suffix}", db.display())));
    }
    for path in paths {
        remove_file_if_exists(&path)?;
    }
    bump_local_data_wipe_epoch(data_dir, uin, false)?;
    Ok(true)
}

/// Acquire the cross-thread lock serializing credential snapshot writes against wipes.
fn lock_credential_wipe() -> std::sync::MutexGuard<'static, ()> {
    CREDENTIAL_WIPE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Monotonic generation counter incremented every time saved credentials are wiped.
pub fn credential_wipe_epoch() -> u64 {
    CREDENTIAL_WIPE_EPOCH.load(std::sync::atomic::Ordering::SeqCst)
}

/// `true` when `uin` is safe to embed in a file name (ASCII letters, digits, `-`, `_`).
///
/// Account ids come from `session.json`, which is untrusted input for path building.
pub fn is_safe_uin(uin: &str) -> bool {
    !uin.is_empty()
        && uin.len() <= 64
        && uin
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Record which account owns the UI and media written from now on (empty = signed out).
/// Bumps [`account_epoch`] whenever the active account changes so in-flight async tasks
/// from the previous account can be discarded cleanly.
pub fn set_active_uin(uin: &str) {
    let next = if is_safe_uin(uin) { uin } else { "" };
    // Recover a poisoned lock instead of silently dropping the switch.
    let mut guard = ACTIVE_UIN
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.as_str() != next {
        *guard = next.to_string();
        ACCOUNT_EPOCH.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Adopt an externally-owned active account and epoch verbatim.
///
/// Unlike [`set_active_uin`], this never bumps/increments the epoch: `epoch`
/// is stored exactly as given (including `0`), even when the uin is unchanged.
/// An empty or unsafe uin clears the active account, matching
/// [`set_active_uin`]. No file IO or other side effects.
///
/// Poison recovery: if the `ACTIVE_UIN` lock is poisoned, the guard is
/// recovered (`into_inner`, like [`lock_credential_wipe`]) so "stored
/// exactly as given" still holds for both halves. The pair is stored
/// together under the lock: a poisoned lock must not silently drop one
/// half of the adoption.
///
/// Contract: callers must guard empty/unsafe uin themselves and skip
/// adoption entirely when signed out. This function does not enforce
/// that guard: `adopt_active_account("", 0)` stores both halves verbatim
/// (clear + epoch 0), and the next [`set_active_uin`] change would then
/// `fetch_add` from 0, reusing epoch 1 for the newly signed-in account —
/// collisions with that epoch are exactly what the guard prevents.
/// Epoch-0 adopt is therefore only safe because callers guard it (for
/// example the IPC client adopts only a non-empty uin from a signed-in
/// snapshot/event); production code goes through the signed-in branches
/// only, never adopt epoch `0` for a signed-out account (for example
/// when a snapshot carries no account).
///
/// Exact-store rewind is intentional: on daemon restart the viewer
/// re-adopts the daemon's (uin, epoch) pair verbatim, even when the epoch
/// goes backwards relative to its previous value, so fresh daemon events
/// are not mistaken for stale local ones.
pub fn adopt_active_account(uin: &str, epoch: u64) {
    let next = if is_safe_uin(uin) { uin } else { "" };
    // Recover a poisoned lock and store the pair together under it.
    let mut guard = ACTIVE_UIN
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = next.to_string();
    ACCOUNT_EPOCH.store(epoch, std::sync::atomic::Ordering::SeqCst);
}

/// Monotonic generation counter incremented every time [`set_active_uin`] switches account.
pub fn account_epoch() -> u64 {
    ACCOUNT_EPOCH.load(std::sync::atomic::Ordering::SeqCst)
}

/// The account that currently owns the UI, or an empty string when signed out.
pub fn active_uin() -> String {
    ACTIVE_UIN.read().map(|g| g.clone()).unwrap_or_default()
}

/// Per-account Sync V2 Curve25519 identity key path (`accounts/<uin>/sync_identity.json`).
pub fn sync_identity_path_for(uin: &str) -> PathBuf {
    if is_safe_uin(uin) {
        let dir = account_dir(uin);
        let _ = std::fs::create_dir_all(&dir);
        dir.join("sync_identity.json")
    } else {
        PathBuf::from("sync_identity.json")
    }
}

/// Per-account Sync V1 RSA-2048 identity key path (`accounts/<uin>/sync_rsa_identity.json`).
pub fn sync_rsa_path_for(uin: &str) -> PathBuf {
    if is_safe_uin(uin) {
        let dir = account_dir(uin);
        let _ = std::fs::create_dir_all(&dir);
        dir.join("sync_rsa_identity.json")
    } else {
        PathBuf::from("sync_rsa_identity.json")
    }
}

/// Saved session snapshot of `uin` (`accounts/<uin>.json`).
pub fn session_snapshot_path(uin: &str) -> PathBuf {
    accounts_dir().join(format!("{uin}.json"))
}

const STARTUP_SNAPSHOT_EXTENSION: &str = "startup-migration";

/// Saved thread-list snapshot of `uin` (`accounts/<uin>_threads.json`).
pub fn threads_snapshot_path(uin: &str) -> PathBuf {
    accounts_dir().join(format!("{uin}_threads.json"))
}

pub fn pending_threads_snapshot_path(uin: &str) -> PathBuf {
    threads_snapshot_path(uin).with_extension(STARTUP_SNAPSHOT_EXTENSION)
}

/// Private storage root of one account (`accounts/<uin>/`).
pub fn account_dir(uin: &str) -> PathBuf {
    accounts_dir().join(uin)
}

/// Image cache directory of `uin`, or the shared cache under `<storage_root>/cache`.
///
/// The directory is not created; use [`ensure_media_cache_dir`] before writing.
pub fn media_cache_dir_for(uin: &str) -> PathBuf {
    let _ = SHARED_MEDIA_CACHE_DIR;
    crate::storage_manager::cache_dir_for(uin)
}

/// Image cache directory of the active account (avatars, thumbnails, stickers).
pub fn media_cache_dir() -> PathBuf {
    media_cache_dir_for(&active_uin())
}

/// [`media_cache_dir`], created on demand so callers can write into it directly.
pub fn ensure_media_cache_dir() -> PathBuf {
    let dir = media_cache_dir();
    // Best effort: a missing cache directory only costs a re-download later.
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// The OS user's own Downloads folder, where photos and videos saved from a chat land.
///
/// Linux honours `XDG_DOWNLOAD_DIR` from `user-dirs.dirs`, so a localised folder name
/// (e.g. `~/Tải về`) is respected; other platforms use `<home>/Downloads`. Falls back to the
/// home directory, then the working directory, when no Downloads folder can be resolved.
pub fn os_downloads_dir() -> PathBuf {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    #[cfg(target_os = "linux")]
    if let Some(home) = &home {
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        if let Ok(contents) = std::fs::read_to_string(config.join("user-dirs.dirs")) {
            if let Some(dir) = parse_xdg_download_dir(&contents, home) {
                return dir;
            }
        }
    }
    match home {
        Some(home) => {
            let downloads = home.join("Downloads");
            if downloads.is_dir() {
                downloads
            } else {
                home
            }
        }
        None => PathBuf::from("."),
    }
}

/// Extract `XDG_DOWNLOAD_DIR` from a `user-dirs.dirs` file. The spec only allows `$HOME/...`
/// or absolute paths; a value equal to `$HOME` itself means "disabled" and is ignored.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_xdg_download_dir(contents: &str, home: &Path) -> Option<PathBuf> {
    let value = contents
        .lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#'))
        .find_map(|l| l.strip_prefix("XDG_DOWNLOAD_DIR="))?
        .trim()
        .trim_matches('"');
    let path = if let Some(rest) = value.strip_prefix("$HOME") {
        let rest = rest.trim_start_matches('/');
        if rest.is_empty() {
            return None;
        }
        home.join(rest)
    } else if value.starts_with('/') {
        PathBuf::from(value)
    } else {
        return None;
    };
    Some(path)
}

/// Folder that receives files downloaded by `uin`, nested under the user's download root
/// so attachments of different accounts never mix.
pub fn account_download_dir(base: &Path, uin: &str) -> PathBuf {
    if is_safe_uin(uin) {
        base.join(uin)
    } else {
        base.to_path_buf()
    }
}

/// True when `path` is an isolated per-account session snapshot (`accounts/<uin>.json`),
/// excluding thread cache snapshots (`*_threads.json`) and subdirectories.
fn is_account_credential_snapshot_file(path: &Path) -> bool {
    path.is_file()
        && path.extension().and_then(|s| s.to_str()) == Some("json")
        && path
            .file_stem()
            .and_then(|s| s.to_str())
            .is_some_and(|stem| !stem.is_empty() && !stem.ends_with("_threads"))
}

/// Remove `path` if present, returning `Ok(true)` if removed and `Ok(false)` when absent.
fn remove_file_if_exists(path: &Path) -> Result<bool> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// True when `data_dir` contains a root `session.json` or any `accounts/<uin>.json` snapshot.
pub fn has_any_saved_credentials_in(data_dir: &Path) -> bool {
    if data_dir.join("session.json").is_file() {
        return true;
    }
    let Ok(entries) = std::fs::read_dir(data_dir.join("accounts")) else {
        return false;
    };
    entries
        .flatten()
        .any(|entry| is_account_credential_snapshot_file(&entry.path()))
}

/// True when the active data directory contains any saved session or account snapshot.
pub fn has_any_saved_credentials() -> bool {
    has_any_saved_credentials_in(Path::new("."))
}

/// Delete `session.json`, `app_lock.json`, and all `accounts/<uin>.json` credential snapshots
/// under `data_dir`, preserving `accounts/*_threads.json`, `accounts/*_history.db*`, and
/// `accounts/<uin>/` subdirectories.
pub fn wipe_all_saved_session_credentials_in(data_dir: &Path) -> Result<usize> {
    let _wipe_guard = lock_credential_wipe();
    CREDENTIAL_WIPE_EPOCH.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let mut removed = 0usize;
    for target in [
        data_dir.join("session.json"),
        data_dir.join(crate::app_lock::APP_LOCK_FILE),
    ] {
        if remove_file_if_exists(&target)? {
            removed += 1;
        }
    }
    let entries = match std::fs::read_dir(data_dir.join("accounts")) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(removed),
        Err(e) => return Err(e.into()),
    };
    for entry_res in entries {
        let entry = entry_res?;
        let path = entry.path();
        if is_account_credential_snapshot_file(&path) && remove_file_if_exists(&path)? {
            removed += 1;
        }
    }
    Ok(removed)
}

/// Wipe all saved session credentials and `app_lock.json` in the active data directory.
pub fn wipe_all_saved_session_credentials() -> Result<usize> {
    wipe_all_saved_session_credentials_in(Path::new("."))
}

/// List all saved accounts in the `accounts/` directory.
pub fn list_saved_accounts(current_uin: &str) -> Vec<AccountProfile> {
    let dir = accounts_dir();
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if is_account_credential_snapshot_file(&path) {
            if let Ok(val) = crate::session_vault::read_session_value(&path) {
                if let Some(login) = val.get("login") {
                        let uin = login
                            .get("uin")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string();
                        if !uin.is_empty() {
                            let phone = login
                                .get("phone")
                                .and_then(|v| v.as_str())
                                .unwrap_or_default()
                                .trim()
                                .to_string();
                            let display_name = account_label(
                                &uin,
                                login
                                    .get("display_name")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or_default(),
                                &phone,
                            );
                            let avatar = login
                                .get("avatar")
                                .and_then(|v| v.as_str())
                                .map(str::to_string);
                            let is_current = uin == current_uin;
                            let last_active_ts = entry
                                .metadata()
                                .and_then(|m| m.modified())
                                .ok()
                                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                                .map(|d| d.as_secs() as i64)
                                .unwrap_or(0);
                            out.push(AccountProfile {
                                uin,
                                display_name,
                                phone,
                                avatar,
                                last_active_ts,
                                is_current,
                            });
                        }
                }
            }
        }
    }
    out.sort_by_key(|t| std::cmp::Reverse(t.last_active_ts));
    out
}

/// Remove legacy root cache/DB files under `data_dir` (`threads_cache.json`, `zalo_history.db`
/// + WAL/SHM) so multi-account switches or QR logins never inherit another account's data.
pub fn remove_legacy_shared_caches_in(data_dir: &Path) {
    for legacy in [
        "threads_cache.json",
        "zalo_history.db",
        "zalo_history.db-wal",
        "zalo_history.db-shm",
    ] {
        let _ = std::fs::remove_file(data_dir.join(legacy));
    }
}

/// Remove legacy root cache/DB files (`threads_cache.json`, `zalo_history.db` + WAL/SHM)
/// so multi-account switches or QR logins never inherit another account's data.
pub fn remove_legacy_shared_caches() {
    remove_legacy_shared_caches_in(Path::new("."));
}

fn any_account_history_db_exists(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|e| {
        e.path()
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n.ends_with("_history.db"))
    })
}

/// Save the live `session.json` under `data_dir` into `accounts/<uin>.json` without acquiring
/// [`CREDENTIAL_WIPE_LOCK`]; callers must already hold it.
fn save_current_account_snapshot_unlocked(data_dir: &Path, uin: &str) -> Result<()> {
    if !is_safe_uin(uin) {
        return Ok(());
    }
    let dir = accounts_dir_in(data_dir);
    std::fs::create_dir_all(&dir)?;

    let live = data_dir.join("session.json");
    if let Ok(raw) = std::fs::read_to_string(&live) {
        if let Ok(opened) = crate::session_vault::open_session_json(&raw) {
            let owner = serde_json::from_str::<serde_json::Value>(opened.plaintext.as_str())
                .ok()
                .and_then(|v| {
                    v.pointer("/login/uin")
                        .and_then(|u| u.as_str())
                        .map(str::to_string)
                });
            if owner.as_deref() == Some(uin) {
                let out_bytes = if opened.was_legacy_plaintext {
                    crate::session_vault::seal_session_json(opened.plaintext.as_bytes())?
                } else {
                    raw.into_bytes()
                };
                crate::data_dir::write_private_atomic(
                    &session_snapshot_path_in(data_dir, uin),
                    &out_bytes,
                )?;
            }
        }
    }

    // One-time migration from the legacy single-account history database.
    let acc_db = dir.join(format!("{uin}_history.db"));
    if !acc_db.exists() && !any_account_history_db_exists(&dir) {
        let legacy_db = data_dir.join("zalo_history.db");
        if legacy_db.exists() {
            let _ = std::fs::copy(&legacy_db, &acc_db);
        }
        let acc_threads = threads_snapshot_path_in(data_dir, uin);
        let legacy_threads = data_dir.join("threads_cache.json");
        if !acc_threads.exists() && legacy_threads.exists() {
            let _ = std::fs::copy(&legacy_threads, &acc_threads);
        }
        remove_legacy_shared_caches_in(data_dir);
    }
    Ok(())
}

/// Save the current session into `accounts/<uin>.json` (only if `session.json` belongs to `uin`).
///
/// Runtime history and thread caches already write directly to `accounts/<uin>_history.db` and
/// `accounts/<uin>_threads.json` — never copy root `zalo_history.db` or `threads_cache.json`
/// over per-account files (except one-time migration from legacy single-account root storage
/// when zero `accounts/*_history.db` existed before).
pub fn save_current_account_snapshot(uin: &str) -> Result<()> {
    let _wipe_guard = lock_credential_wipe();
    save_current_account_snapshot_unlocked(Path::new("."), uin)
}

/// Guarded background snapshot sync parameterized by `data_dir`, epoch source, and active UIN
/// lookup so tests stay isolated from global `ACTIVE_UIN` and the working directory.
fn sync_background_account_snapshot_in_with<F>(
    data_dir: &Path,
    uin: &str,
    epoch_at_read: u64,
    epoch_counter: &std::sync::atomic::AtomicU64,
    active_uin_fn: F,
) -> Result<bool>
where
    F: FnOnce() -> String,
{
    if !is_safe_uin(uin) {
        return Ok(false);
    }
    let _wipe_guard = lock_credential_wipe();
    if epoch_counter.load(std::sync::atomic::Ordering::SeqCst) != epoch_at_read {
        return Ok(false);
    }
    if active_uin_fn().is_empty() {
        return Ok(false);
    }
    if !data_dir.join("session.json").exists() {
        return Ok(false);
    }
    let snapshot = session_snapshot_path_in(data_dir, uin);
    if !snapshot.exists() {
        save_current_account_snapshot_unlocked(data_dir, uin)?;
        return Ok(snapshot.exists());
    }
    refresh_session_snapshot_unlocked(data_dir, uin)
}

/// Create or refresh `accounts/<uin>.json` for `background_accounts::supervise`, aborting
/// immediately if a credential wipe bumped [`credential_wipe_epoch`] since `epoch_at_read`,
/// if [`active_uin`] was cleared, or if `session.json` no longer exists.
pub fn sync_background_account_snapshot(uin: &str, epoch_at_read: u64) -> Result<bool> {
    sync_background_account_snapshot_in_with(
        Path::new("."),
        uin,
        epoch_at_read,
        &CREDENTIAL_WIPE_EPOCH,
        active_uin,
    )
}

/// Switch to a target account:
/// 1. Saves current account's `session.json` snapshot (if `session.json` matches `current_uin`)
/// 2. Removes stale root `threads_cache.json` / `zalo_history.db` so accounts stay strictly isolated
/// 3. Restores `accounts/<target_uin>.json` into `session.json`
pub fn switch_to_account(current_uin: &str, target_uin: &str) -> Result<()> {
    if !is_safe_uin(target_uin) {
        anyhow::bail!("Target UIN không hợp lệ");
    }
    if let Err(error) = finalize_interrupted_local_data_wipe_in(Path::new("."), target_uin) {
        crate::logger::log_error("account::switch_finalize_wipe", &error.to_string());
    }
    if is_safe_uin(current_uin) {
        let _ = save_current_account_snapshot(current_uin);
    }
    remove_legacy_shared_caches();

    let target_session = session_snapshot_path(target_uin);
    if !target_session.exists() {
        anyhow::bail!("Không tìm thấy dữ liệu phiên của tài khoản {target_uin}");
    }
    let raw = std::fs::read_to_string(&target_session)?;
    let opened = crate::session_vault::open_session_json(&raw)?;
    // Same owner test as the save path before replacing the live file.
    let val: serde_json::Value = serde_json::from_str(opened.plaintext.as_str())
        .map_err(|e| anyhow::anyhow!("Phiên tài khoản {target_uin} không hợp lệ: {e}"))?;
    let owner = val
        .pointer("/login/uin")
        .and_then(|u| u.as_str())
        .unwrap_or_default();
    if owner != target_uin {
        anyhow::bail!(
            "Phiên tài khoản {target_uin} thuộc về tài khoản khác ({})",
            if owner.is_empty() { "không rõ" } else { owner }
        );
    }
    let out_bytes = if opened.was_legacy_plaintext {
        crate::session_vault::seal_session_json(opened.plaintext.as_bytes())?
    } else {
        raw.into_bytes()
    };
    crate::data_dir::write_private_atomic(Path::new("session.json"), &out_bytes)?;
    set_active_uin(target_uin);
    Ok(())
}

/// Remove `path` recursively if present, returning `Ok(true)` if removed and `Ok(false)` when absent.
fn remove_dir_all_if_exists(path: &Path) -> Result<bool> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Delete a saved account and all of its isolated history/cache/sync files from `<data_dir>/accounts/`.
///
/// Account deletion is a local-data lifecycle boundary: the per-account process lock is
/// held and the wipe generation is bumped so delayed work captured earlier is invalidated.
///
/// Callers must run this off the UI thread: it takes the credential-wipe mutex and the
/// account process lock (`GuiApp::spawn_saved_account_delete` owns the GUI path).
pub fn delete_saved_account_in(data_dir: &Path, uin: &str) -> Result<()> {
    if !is_safe_uin(uin) {
        return Ok(());
    }
    let _data_wipe = begin_local_data_wipe_in(data_dir, uin)?;
    let dir = accounts_dir_in(data_dir);
    let mut errors = Vec::<String>::new();

    let session_file = dir.join(format!("{uin}.json"));
    if let Err(e) = remove_file_if_exists(&session_file) {
        errors.push(format!("{}: {e}", session_file.display()));
    }

    for suffix in ["_threads.json", "_history.db", "_history.db-wal", "_history.db-shm"] {
        let target = dir.join(format!("{uin}{suffix}"));
        if let Err(e) = remove_file_if_exists(&target) {
            errors.push(format!("{}: {e}", target.display()));
        }
    }

    let pending =
        threads_snapshot_path_in(data_dir, uin).with_extension(STARTUP_SNAPSHOT_EXTENSION);
    if let Err(e) = remove_file_if_exists(&pending) {
        errors.push(format!("{}: {e}", pending.display()));
    }

    let account_subdir = dir.join(uin);
    if let Err(e) = remove_dir_all_if_exists(&account_subdir) {
        errors.push(format!("{}: {e}", account_subdir.display()));
    }

    if !errors.is_empty() {
        anyhow::bail!(
            "Không thể xóa hoàn toàn dữ liệu tài khoản {uin}: {}",
            errors.join("; ")
        );
    }
    Ok(())
}

/// Delete a saved account and all of its isolated history/cache/sync files from `accounts/`.
pub fn delete_saved_account(uin: &str) -> Result<()> {
    if !is_safe_uin(uin) {
        return Ok(());
    }
    let res = delete_saved_account_in(Path::new("."), uin);
    crate::background_accounts::request_reconcile();
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    // The active account statics are process-global, so the adopt tests
    // serialize against each other on the shared lock and restore the previous
    // values on drop, even when a test panics. Scheduler scope tests take the
    // same lock: other tests/code that read the statics indirectly (via
    // `active_uin()` / `account_epoch()` callers) are not serialized by it, so
    // adopt tests must not assume a quiescent global beyond their fellow tests.
    /// Restores the previous active uin/epoch when dropped.
    struct ActiveAccountGuard {
        uin: String,
        epoch: u64,
    }

    impl Drop for ActiveAccountGuard {
        fn drop(&mut self) {
            adopt_active_account(&self.uin, self.epoch);
        }
    }

    fn lock_adopt_tests() -> std::sync::MutexGuard<'static, ()> {
        ACTIVE_ACCOUNT_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Snapshot the current statics; call only while holding the test lock.
    fn snapshot_active_account() -> ActiveAccountGuard {
        ActiveAccountGuard {
            uin: active_uin(),
            epoch: account_epoch(),
        }
    }

    #[test]
    fn adopt_active_account_sets_exact_values_without_bumping() {
        let _lock = lock_adopt_tests();
        let _restore = snapshot_active_account();

        adopt_active_account("123456789", 42);
        assert_eq!(active_uin(), "123456789");
        assert_eq!(account_epoch(), 42);

        // Adopting again replaces both values; it must not increment.
        adopt_active_account("987654321", 42);
        assert_eq!(active_uin(), "987654321");
        assert_eq!(account_epoch(), 42);

        // The epoch is stored exactly as given, even when it goes down / is 0,
        // and an empty uin clears the active account (as in set_active_uin("")).
        // Callers skip adoption entirely when signed out; production code must
        // never rely on this signed-out form (see the fn docs).
        adopt_active_account("", 0);
        assert_eq!(active_uin(), "");
        assert_eq!(account_epoch(), 0);
    }

    #[test]
    fn adopt_active_account_with_unsafe_uin_clears_account_and_stores_epoch() {
        let _lock = lock_adopt_tests();
        let _restore = snapshot_active_account();
        let too_long = "a".repeat(65);

        // Unsafe uins (path separators, whitespace, non-ASCII, over the
        // 64-byte cap) clear the active account like an empty uin, while
        // the adopted epoch is still stored exactly as given.
        for unsafe_uin in ["bad/path", "../123", "has space", "xin chào", too_long.as_str()] {
            adopt_active_account(unsafe_uin, 77);
            assert_eq!(
                active_uin(),
                "",
                "unsafe uin {unsafe_uin:?} must clear the active account"
            );
            assert_eq!(account_epoch(), 77);
        }

        // Safe uins with `-`/`_` are stored verbatim.
        adopt_active_account("abc-123_XYZ", 5);
        assert_eq!(active_uin(), "abc-123_XYZ");
        assert_eq!(account_epoch(), 5);
    }

    fn wipe_test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ctdozlite-wipe-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn local_data_wipe_epoch_is_odd_while_wiping_and_even_after() {
        let dir = wipe_test_dir("epoch");
        let uin = "123456789";
        assert_eq!(local_data_wipe_epoch_in(&dir, uin), 0);
        {
            let _guard = begin_local_data_wipe_in(&dir, uin).unwrap();
            assert_eq!(local_data_wipe_epoch_in(&dir, uin) & 1, 1);
        }
        let settled = local_data_wipe_epoch_in(&dir, uin);
        assert_eq!(settled & 1, 0);
        assert!(settled >= 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn finalize_interrupted_local_data_wipe_removes_files_and_settles_even() {
        let dir = wipe_test_dir("finalize");
        let uin = "123456789";
        let accounts = accounts_dir_in(&dir);
        std::fs::create_dir_all(&accounts).unwrap();
        let db = accounts.join(format!("{uin}_history.db"));
        let mut files = vec![
            db.clone(),
            PathBuf::from(format!("{}-wal", db.display())),
            PathBuf::from(format!("{}-shm", db.display())),
            threads_snapshot_path_in(&dir, uin),
            threads_snapshot_path_in(&dir, uin).with_extension(STARTUP_SNAPSHOT_EXTENSION),
        ];
        for file in &files {
            std::fs::write(file, b"data").unwrap();
        }
        bump_local_data_wipe_epoch(&dir, uin, true).unwrap();
        assert_eq!(local_data_wipe_epoch_in(&dir, uin) & 1, 1);

        assert!(finalize_interrupted_local_data_wipe_in(&dir, uin).unwrap());
        assert_eq!(local_data_wipe_epoch_in(&dir, uin) & 1, 0);
        for file in files.drain(..) {
            assert!(!file.exists(), "{} must be removed", file.display());
        }
        assert!(!finalize_interrupted_local_data_wipe_in(&dir, uin).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn finalize_interrupted_local_data_wipe_keeps_settled_data() {
        let dir = wipe_test_dir("settled");
        let uin = "123456789";
        let accounts = accounts_dir_in(&dir);
        std::fs::create_dir_all(&accounts).unwrap();
        let db = accounts.join(format!("{uin}_history.db"));
        std::fs::write(&db, b"data").unwrap();

        assert!(!finalize_interrupted_local_data_wipe_in(&dir, uin).unwrap());
        assert!(db.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
