//! Zalo-style 3-tier local data storage manager:
//! 1. Media (`<storage_root>/media/<uin>/{photos,videos,files,voices}`)
//! 2. Cache (`<storage_root>/cache/<uin>` + shared cache)
//! 3. System (`accounts/*_history.db`, session & settings JSONs)

use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaCategory {
    Photos,
    Videos,
    Files,
    Voices,
}

impl MediaCategory {
    pub fn folder_name(self) -> &'static str {
        match self {
            Self::Photos => "photos",
            Self::Videos => "videos",
            Self::Files => "files",
            Self::Voices => "voices",
        }
    }

    pub fn label_vi(self) -> &'static str {
        match self {
            Self::Photos => "Ảnh",
            Self::Videos => "Video",
            Self::Files => "File đính kèm",
            Self::Voices => "Tin nhắn thoại",
        }
    }

    pub fn from_filename(name: &str) -> Self {
        let ext = name
            .rsplit_once('.')
            .map(|(_, e)| e.trim().to_ascii_lowercase())
            .unwrap_or_default();
        match ext.as_str() {
            "jpg" | "jpeg" | "png" | "webp" | "gif" | "bmp" | "heic" | "jxl" | "avif" | "ico" => {
                Self::Photos
            }
            "mp4" | "mov" | "webm" | "mkv" | "m4v" | "avi" => Self::Videos,
            "aac" | "amr" | "m4a" | "mp3" | "ogg" | "opus" | "wav" | "flac" => Self::Voices,
            _ => Self::Files,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct StorageSnapshot {
    pub storage_root: PathBuf,
    pub drive_label: String,
    pub disk_total_bytes: u64,
    pub disk_free_bytes: u64,
    pub media_photos_bytes: u64,
    pub media_videos_bytes: u64,
    pub media_files_bytes: u64,
    pub media_voices_bytes: u64,
    pub media_other_bytes: u64,
    pub media_total_bytes: u64,
    pub cache_bytes: u64,
    pub system_bytes: u64,
    pub zalo_total_bytes: u64,
    pub updated_at_label: String,
}

/// Disk bytes of one thread's media, matched against the real cache file listing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThreadMediaSize {
    pub thread_id: String,
    pub thread_name: String,
    pub bytes: u64,
    pub file_count: usize,
}

/// One completed per-thread media size computation for the storage UI.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThreadMediaSizes {
    pub account_uin: String,
    pub threads: Vec<ThreadMediaSize>,
    /// Cache bytes attributed to at least one thread (each file counted once).
    pub matched_bytes: u64,
    /// Cache bytes no thread url set matched; kept on disk and only reported.
    pub unmatched_bytes: u64,
    pub computed_at_label: String,
    pub error: Option<String>,
}

/// Outcome of deleting one thread's matched cache files.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThreadMediaDeleteResult {
    pub thread_id: String,
    pub freed_bytes: u64,
    pub deleted_files: usize,
    /// Set when the deletion never ran (missing account, missing or unreadable
    /// database); `freed_bytes` and `deleted_files` are then zero and must not
    /// be shown as a successful zero-file cleanup.
    pub error: Option<String>,
}

/// Maintenance requests served by the storage worker thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageCmd {
    ComputeThreadMediaSizes { account_uin: String },
    DeleteThreadMediaCache { account_uin: String, thread_id: String },
    ClearAllCaches,
}

static CUSTOM_STORAGE_ROOT: RwLock<Option<PathBuf>> = RwLock::new(None);
static SCAN_IN_PROGRESS: AtomicBool = AtomicBool::new(false);
static LATEST_SNAPSHOT: Mutex<Option<StorageSnapshot>> = Mutex::new(None);
static DOWNLOAD_PROBE_SEQ: AtomicU64 = AtomicU64::new(0);
static THREAD_MEDIA_SIZES: Mutex<Option<ThreadMediaSizes>> = Mutex::new(None);
static THREAD_MEDIA_BUSY: AtomicBool = AtomicBool::new(false);
static CACHE_CLEAR_BUSY: AtomicBool = AtomicBool::new(false);
static CACHE_CLEAR_FREED: Mutex<Option<u64>> = Mutex::new(None);
static LAST_THREAD_MEDIA_DELETE: Mutex<Option<ThreadMediaDeleteResult>> = Mutex::new(None);
static STORAGE_CMD_TX: RwLock<Option<std::sync::mpsc::Sender<StorageCmd>>> = RwLock::new(None);

const MEDIA_EXTENSIONS: [&str; 12] = [
    "jpg", "jpeg", "png", "webp", "gif", "bmp", "heic", "mp4", "mov", "webm", "mkv", "m4v",
];

/// Resolve the configured user download directory path without creating directories.
/// Trims `configured`; empty values fall back to [`crate::account_manager::os_downloads_dir`].
pub fn resolve_user_download_dir_path(configured: &str) -> PathBuf {
    let trimmed = configured.trim();
    if trimmed.is_empty() {
        crate::account_manager::os_downloads_dir()
    } else {
        PathBuf::from(trimmed)
    }
}

/// Resolve and ensure the user download directory exists as a real directory.
///
/// # Errors
/// Returns a Vietnamese error message containing the target path when the path already exists
/// as a non-directory (including regular files or broken/file symlinks) or cannot be created.
pub fn ensure_user_download_dir(configured: &str) -> Result<PathBuf, String> {
    let dir = resolve_user_download_dir_path(configured);
    if let Ok(meta) = std::fs::symlink_metadata(&dir) {
        if meta.file_type().is_symlink() {
            match std::fs::metadata(&dir) {
                Ok(target_meta) if target_meta.is_dir() => {}
                _ => {
                    return Err(format!(
                        "Đường dẫn tải về không phải là thư mục: {}",
                        dir.display()
                    ));
                }
            }
        } else if !meta.is_dir() {
            return Err(format!(
                "Đường dẫn tải về không phải là thư mục: {}",
                dir.display()
            ));
        }
    }
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("Không thể tạo thư mục tải về ({}): {e}", dir.display()))?;
    if !dir.is_dir() {
        return Err(format!(
            "Đường dẫn tải về không phải là thư mục: {}",
            dir.display()
        ));
    }
    Ok(dir)
}

/// Ensure the configured user download directory exists and accepts new files via an atomic
/// unique write probe so read-only or unwritable targets fail fast before downloading.
///
/// # Errors
/// Returns a Vietnamese error message when the directory cannot be created, is not a directory,
/// or rejects creating a temporary probe file.
pub fn ensure_writable_download_dir(configured: &str) -> Result<PathBuf, String> {
    let dir = ensure_user_download_dir(configured)?;
    let pid = std::process::id();
    for _ in 0..16 {
        let seq = DOWNLOAD_PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
        let probe_path = dir.join(format!(".ctdozlite_dl_probe_{pid}_{seq}"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe_path)
        {
            Ok(file) => {
                drop(file);
                let _ = std::fs::remove_file(&probe_path);
                return Ok(dir);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "Không thể ghi vào thư mục tải về ({}): {e}",
                    dir.display()
                ));
            }
        }
    }
    Err(format!(
        "Không thể kiểm tra quyền ghi vào thư mục tải về ({})",
        dir.display()
    ))
}

/// Pick a safe flat file name for saved media: uses `hint` when it already carries a known media
/// extension, else the URL's last path segment, else `zalo_<ts>.<ext>` derived from `content_type`.
pub fn sanitize_media_file_name(hint: &str, url: &str, content_type: &str, ts: i64) -> String {
    fn media_ext(name: &str) -> Option<&str> {
        let (stem, ext) = name.rsplit_once('.')?;
        (!stem.is_empty() && MEDIA_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
            .then_some(ext)
    }
    fn sanitize(name: &str) -> String {
        let cleaned: String = name
            .chars()
            .map(|c| match c {
                '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
                c if c.is_control() => '_',
                c => c,
            })
            .collect();
        cleaned.trim().trim_matches('.').to_string()
    }

    let hint = sanitize(hint);
    if media_ext(&hint).is_some() {
        return hint;
    }
    let path = url.split(['?', '#']).next().unwrap_or_default();
    let segment = sanitize(path.rsplit(['/', '\\']).next().unwrap_or_default());
    if media_ext(&segment).is_some() {
        return segment;
    }
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let ext = match mime.as_str() {
        "image/png" => "png",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/bmp" => "bmp",
        "image/heic" => "heic",
        "video/quicktime" => "mov",
        "video/webm" => "webm",
        m if m.starts_with("video/") => "mp4",
        _ => "jpg",
    };
    format!("zalo_{ts}.{ext}")
}

/// User-facing message used when a download or copy is cancelled.
pub const DOWNLOAD_CANCELLED_MSG: &str = "Đã huỷ tải xuống";

/// Chunk size for cancellable copies into the download directory.
const COPY_CHUNK_BYTES: usize = 64 * 1024;

/// Copy an existing local file (such as a cached video) into the configured user download
/// directory using atomic unique naming without overwriting existing files.
///
/// # Errors
/// Returns a Vietnamese error message when the download directory is invalid/unwritable,
/// `file_name` is unsafe, `src_path` cannot be opened, or copying fails.
pub fn copy_file_to_user_download_dir(
    src_path: &Path,
    configured_download_dir: &str,
    file_name: &str,
) -> Result<(String, String), String> {
    copy_file_to_user_download_dir_cancellable(
        src_path,
        configured_download_dir,
        file_name,
        &crate::media_resources::RequestGeneration::default(),
        0,
        |_, _| {},
    )
}

/// Copy `src_path` into the configured download directory while reporting bytes written and
/// stopping at the next chunk boundary once `generation` says `ticket` is stale.
///
/// `on_progress` runs on the calling (blocking) thread with `(copied, total)`; callers are
/// expected to hand it to `spawn_blocking` from an async context.
///
/// # Errors
/// Returns a Vietnamese message when the directory is invalid, a file cannot be read or
/// written, or the copy was cancelled (the destination file is removed then).
pub fn copy_file_to_user_download_dir_cancellable(
    src_path: &Path,
    configured_download_dir: &str,
    file_name: &str,
    generation: &crate::media_resources::RequestGeneration,
    ticket: u64,
    mut on_progress: impl FnMut(u64, u64),
) -> Result<(String, String), String> {
    use std::io::{Read, Write};

    generation
        .check(ticket)
        .map_err(|_| DOWNLOAD_CANCELLED_MSG.to_string())?;
    let target_dir = ensure_writable_download_dir(configured_download_dir)?;
    let mut src = std::fs::File::open(src_path)
        .map_err(|e| format!("Không thể đọc tập tin nguồn: {e}"))?;
    let total = src.metadata().map(|meta| meta.len()).unwrap_or(0);
    let (mut dest, final_name, dest_path) = create_unique_file_atomic(&target_dir, file_name)?;
    let mut buf = vec![0u8; COPY_CHUNK_BYTES];
    let mut copied = 0u64;
    let result = loop {
        if generation.check(ticket).is_err() {
            break Err(DOWNLOAD_CANCELLED_MSG.to_string());
        }
        let read = match src.read(&mut buf) {
            Ok(0) => break Ok(()),
            Ok(read) => read,
            Err(e) => break Err(format!("Không thể đọc tập tin nguồn: {e}")),
        };
        if let Err(e) = dest.write_all(&buf[..read]) {
            break Err(format!("Không thể lưu tập tin: {e}"));
        }
        copied += read as u64;
        on_progress(copied, total);
    };
    match result.and_then(|()| dest.flush().map_err(|e| format!("Không thể lưu tập tin: {e}"))) {
        Ok(()) => Ok((final_name, dest_path.display().to_string())),
        Err(e) => {
            drop(dest);
            let _ = std::fs::remove_file(&dest_path);
            Err(e)
        }
    }
}

/// Tries to rename `part_path` onto `dest_path` without replacing an
/// existing destination, using Linux `renameat2` with
/// `RENAME_NOREPLACE` so the uniqueness check and the rename are one
/// atomic syscall instead of an existence probe followed by a rename
/// that a concurrent creator could race.
///
/// The `unsafe` call is sound here because both paths are converted to
/// owned NUL-terminated `CString`s that outlive the call, the pointers
/// are valid for the syscall's duration, and the descriptors are
/// `AT_FDCWD` with no flags beyond `RENAME_NOREPLACE`. Any error
/// (including `EEXIST`, or a path that cannot be represented as a C
/// string) returns false so the caller treats the name as taken and
/// advances to the next suffix.
#[cfg(target_os = "linux")]
fn rename_part_no_replace(part_path: &Path, dest_path: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let Ok(old_path) = CString::new(part_path.as_os_str().as_bytes()) else {
        return false;
    };
    let Ok(new_path) = CString::new(dest_path.as_os_str().as_bytes()) else {
        return false;
    };
    let renamed = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            old_path.as_ptr(),
            libc::AT_FDCWD,
            new_path.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    renamed == 0
}

/// Renames a completed `.part` file into `target_dir` under the first free unique name derived
/// from `name` (`name`, `name (1)`, …), returning the final name and full path.
///
/// On Linux the fallback after a failed hard link renames with
/// `renameat2(RENAME_NOREPLACE)` (see [`rename_part_no_replace`]), so an
/// existing destination is never overwritten even when another creator
/// claims the name between iterations; other platforms keep the
/// existence probe plus `rename` fallback.
///
/// # Errors
/// Returns a Vietnamese message when `name` is unsafe, `target_dir` cannot be created, or the
/// rename fails for a reason other than a name collision.
pub fn finalize_part_file(
    target_dir: &Path,
    name: &str,
    part_path: &Path,
) -> Result<(String, String), String> {
    validate_atomic_file_name(name)?;
    std::fs::create_dir_all(target_dir)
        .map_err(|e| format!("Không thể tạo thư mục lưu file: {e}"))?;
    let (stem, ext) = match name.rfind('.') {
        Some(dot) if dot > 0 && dot + 1 < name.len() => (&name[..dot], Some(&name[dot + 1..])),
        _ => (name, None),
    };
    for suffix_idx in 0_u32..=10_000 {
        let final_name = if suffix_idx == 0 {
            name.to_string()
        } else {
            match ext {
                Some(e) => format!("{stem} ({suffix_idx}).{e}"),
                None => format!("{stem} ({suffix_idx})"),
            }
        };
        let dest_path = target_dir.join(&final_name);
        match std::fs::hard_link(part_path, &dest_path) {
            Ok(()) => {
                let _ = std::fs::remove_file(part_path);
                return Ok((final_name, dest_path.display().to_string()));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => {
                #[cfg(target_os = "linux")]
                {
                    if rename_part_no_replace(part_path, &dest_path) {
                        return Ok((final_name, dest_path.display().to_string()));
                    }
                    continue;
                }
                #[cfg(not(target_os = "linux"))]
                {
                    if dest_path.exists() || dest_path.symlink_metadata().is_ok() {
                        continue;
                    }
                    match std::fs::rename(part_path, &dest_path) {
                        Ok(()) => return Ok((final_name, dest_path.display().to_string())),
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                        Err(e) => return Err(format!("Không thể hoàn tất tập tin: {e}")),
                    }
                }
            }
        }
    }
    Err("Không thể tạo tên tập tin duy nhất sau 10000 lần thử".to_string())
}

/// Configure the custom storage root from `AppSettings`. Empty string = current data directory.
pub fn set_storage_root(custom: &str) {
    let trimmed = custom.trim();
    let next = if trimmed.is_empty() {
        None
    } else {
        Some(PathBuf::from(trimmed))
    };
    if let Ok(mut guard) = CUSTOM_STORAGE_ROOT.write() {
        *guard = next;
    }
}

/// Active storage root where `media/` and `cache/` live.
pub fn storage_root() -> PathBuf {
    if let Ok(guard) = CUSTOM_STORAGE_ROOT.read() {
        if let Some(ref custom) = *guard {
            return custom.clone();
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Root folder holding all per-account media (`<storage_root>/media`).
pub fn media_root() -> PathBuf {
    storage_root().join("media")
}

/// Per-account media folder (`<storage_root>/media/<uin>` or `<storage_root>/media/shared`).
pub fn media_account_dir(uin: &str) -> PathBuf {
    let bucket = if crate::account_manager::is_safe_uin(uin) {
        uin
    } else {
        "shared"
    };
    media_root().join(bucket)
}

/// Ensure all 4 media category subdirectories exist for `uin` and return the requested category folder.
pub fn ensure_media_category_dir(uin: &str, category: MediaCategory) -> PathBuf {
    let base = media_account_dir(uin);
    for cat in [
        MediaCategory::Photos,
        MediaCategory::Videos,
        MediaCategory::Files,
        MediaCategory::Voices,
    ] {
        let _ = std::fs::create_dir_all(base.join(cat.folder_name()));
    }
    base.join(category.folder_name())
}

/// Ensure all 4 media category subdirectories exist for `uin` and return `<storage_root>/media/<uin>`.
pub fn ensure_media_account_dir(uin: &str) -> PathBuf {
    let _ = ensure_media_category_dir(uin, MediaCategory::Photos);
    media_account_dir(uin)
}

/// Root folder holding temporary caches (`<storage_root>/cache`).
pub fn cache_root() -> PathBuf {
    storage_root().join("cache")
}

/// Per-account cache directory (`<storage_root>/cache/<uin>` or `<storage_root>/cache/shared`).
pub fn cache_dir_for(uin: &str) -> PathBuf {
    let bucket = if crate::account_manager::is_safe_uin(uin) {
        uin
    } else {
        "shared"
    };
    cache_root().join(bucket)
}

/// Move `media/` and `cache/` from the previous storage root into `new_root`, then activate `new_root`.
pub fn relocate_storage_root(new_root: &Path) -> Result<(), String> {
    std::fs::create_dir_all(new_root)
        .map_err(|e| format!("Không thể tạo thư mục lưu trữ mới: {e}"))?;
    let probe = new_root.join(".zalo_storage_probe");
    std::fs::write(&probe, b"ok")
        .map_err(|e| format!("Thư mục mới không có quyền ghi: {e}"))?;
    let _ = std::fs::remove_file(&probe);

    let old_root = storage_root();
    relocate_storage_dirs(&old_root, new_root)?;
    set_storage_root(&new_root.display().to_string());
    Ok(())
}

fn canonicalize_for_compare(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let mut missing = Vec::new();
    let mut cur = path;
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            missing.push(name.to_os_string());
        }
        if let Ok(mut base) = std::fs::canonicalize(parent) {
            for part in missing.iter().rev() {
                base.push(part);
            }
            return base;
        }
        cur = parent;
    }
    path.to_path_buf()
}

/// Move `media/` and `cache/` from `old_root` into `new_root`, rejecting nested paths and
/// preserving all source data if any copy fails or encounters an existing destination file.
pub fn relocate_storage_dirs(old_root: &Path, new_root: &Path) -> Result<(), String> {
    let old_canon = canonicalize_for_compare(old_root);
    let new_canon = canonicalize_for_compare(new_root);

    if old_canon != new_canon {
        if new_canon.starts_with(&old_canon) || old_canon.starts_with(&new_canon) {
            return Err(
                "Thư mục lưu trữ mới không được lồng bên trong hoặc chứa thư mục hiện tại."
                    .to_string(),
            );
        }
        let mut copied_sources = Vec::new();
        for sub in ["media", "cache"] {
            let src = old_root.join(sub);
            let dst = new_root.join(sub);
            if src.is_dir() {
                copy_dir_recursive(&src, &dst)
                    .map_err(|e| format!("Không thể sao chép thư mục {sub}: {e}"))?;
                copied_sources.push(src);
            } else {
                std::fs::create_dir_all(&dst)
                    .map_err(|e| format!("Không thể tạo thư mục {sub}: {e}"))?;
            }
        }
        for src in copied_sources {
            let _ = std::fs::remove_dir_all(&src);
        }
    } else {
        std::fs::create_dir_all(new_root.join("media"))
            .map_err(|e| format!("Không thể tạo thư mục media: {e}"))?;
        std::fs::create_dir_all(new_root.join("cache"))
            .map_err(|e| format!("Không thể tạo thư mục cache: {e}"))?;
    }
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let src_path = entry.path();
        let dest_path = dst.join(entry.file_name());
        if ty.is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                format!("Không hỗ trợ liên kết tượng trưng: {}", src_path.display()),
            ));
        }
        if ty.is_dir() {
            copy_dir_recursive(&src_path, &dest_path)?;
        } else if ty.is_file() {
            if dest_path.exists() || dest_path.symlink_metadata().is_ok() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!("Tập tin đích đã tồn tại: {}", dest_path.display()),
                ));
            }
            std::fs::copy(&src_path, &dest_path)?;
        } else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                format!("Không hỗ trợ mục: {}", src_path.display()),
            ));
        }
    }
    Ok(())
}

fn validate_atomic_file_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('\0')
        || name.contains('/')
        || name.contains('\\')
    {
        return Err("Tên tập tin không hợp lệ".to_string());
    }
    let mut comps = Path::new(name).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err("Tên tập tin không hợp lệ".to_string()),
    }
}

/// Atomically create a unique empty file in `target_dir` for `name` (appending ` (1)`, ` (2)`, ...
/// before the extension on collision) using `create_new(true)`.
/// Returns `(open_file, final_name, dest_path)`.
///
/// # Errors
/// Returns an error if `name` is empty or contains traversal/path-separator characters,
/// if `target_dir` cannot be created, or if file creation fails.
pub fn create_unique_file_atomic(
    target_dir: &Path,
    name: &str,
) -> Result<(std::fs::File, String, PathBuf), String> {
    validate_atomic_file_name(name)?;
    std::fs::create_dir_all(target_dir)
        .map_err(|e| format!("Không thể tạo thư mục lưu file: {e}"))?;

    let (stem, ext) = match name.rfind('.') {
        Some(dot_idx) if dot_idx > 0 && dot_idx + 1 < name.len() => {
            (&name[..dot_idx], Some(&name[dot_idx + 1..]))
        }
        _ => (name, None),
    };

    for suffix_idx in 0_u32..=10_000 {
        let final_name = if suffix_idx == 0 {
            name.to_string()
        } else {
            match ext {
                Some(e) => format!("{stem} ({suffix_idx}).{e}"),
                None => format!("{stem} ({suffix_idx})"),
            }
        };
        let dest_path = target_dir.join(&final_name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dest_path)
        {
            Ok(file) => return Ok((file, final_name, dest_path)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("Không thể ghi tập tin: {e}")),
        }
    }

    Err("Không thể tạo tên tập tin duy nhất sau 10000 lần thử".to_string())
}

/// Atomically create a unique file in `target_dir` for `name` (appending ` (1)`, ` (2)`, ...
/// before the extension on collision) and write `bytes`. Returns `(final_name, full_path)`.
pub fn write_unique_file_atomic(
    target_dir: &Path,
    name: &str,
    bytes: &[u8],
) -> Result<(String, String), String> {
    use std::io::Write;

    let (mut file, final_name, dest_path) = create_unique_file_atomic(target_dir, name)?;
    if let Err(e) = file.write_all(bytes).and_then(|()| file.flush()) {
        drop(file);
        let _ = std::fs::remove_file(&dest_path);
        return Err(format!("Không thể ghi tập tin: {e}"));
    }
    Ok((final_name, dest_path.display().to_string()))
}

/// Delete all temporary cache files (`cache/`, legacy `stickers_cache/`, and `accounts/*/media_cache/`).
/// Returns total bytes freed.
pub fn clear_all_caches() -> u64 {
    let mut freed = 0u64;
    let c_root = cache_root();
    freed += clear_dir_contents(&c_root);
    let _ = std::fs::create_dir_all(&c_root);

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let legacy_shared = cwd.join("stickers_cache");
    if legacy_shared.is_dir() {
        freed += clear_dir_contents(&legacy_shared);
        let _ = std::fs::remove_dir(&legacy_shared);
    }
    let accounts = cwd.join("accounts");
    if let Ok(entries) = std::fs::read_dir(&accounts) {
        for entry in entries.flatten() {
            let legacy_mc = entry.path().join("media_cache");
            if legacy_mc.is_dir() {
                freed += clear_dir_contents(&legacy_mc);
                let _ = std::fs::remove_dir(&legacy_mc);
            }
        }
    }
    freed
}

/// Default automatic disk budget for temporary cache files (`cache/`): 64 MiB.
pub const DEFAULT_CACHE_DISK_BUDGET: u64 = 64 * 1024 * 1024;

/// Evict oldest files (by modification time) in `cache/`, `media/` and its category
/// directories until total size is at or below `max_bytes`. Backup media files are
/// pinned: they are never counted as prunable nor deleted. Returns total bytes freed.
pub fn prune_cache_to_budget(max_bytes: u64) -> u64 {
    let mut files: Vec<(PathBuf, u64, std::time::SystemTime)> = Vec::new();
    let mut total = 0u64;
    for root in [cache_root(), media_root()] {
        if is_symlink_path(&root) {
            continue;
        }
        if root.is_dir() {
            collect_cache_files(&root, &mut files, &mut total);
        }
    }
    if total <= max_bytes {
        return 0;
    }
    files.sort_by_key(|(_, _, mtime)| *mtime);
    let mut freed = 0u64;
    for (path, len, _) in files {
        if total.saturating_sub(freed) <= max_bytes {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            freed = freed.saturating_add(len);
        }
    }
    freed
}

/// True for files the storage cleanup must never delete: restored backup media
/// (`thumb_backup_<generation>_<hash>.png`, `hd_backup_<...>.png`) belongs to
/// `backup_media_ref` rows, which are database-owned user data, not cache.
fn is_protected_cache_file(name: &str) -> bool {
    name.contains("_backup_")
}

fn collect_cache_files(
    dir: &Path,
    out: &mut Vec<(PathBuf, u64, std::time::SystemTime)>,
    total: &mut u64,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = path.symlink_metadata() else {
            continue;
        };
        if meta.is_dir() {
            collect_cache_files(&path, out, total);
        } else if meta.is_file() {
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(is_protected_cache_file)
            {
                continue;
            }
            let len = meta.len();
            *total = total.saturating_add(len);
            let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
            out.push((path, len, mtime));
        }
    }
}

/// True when `path` itself is a symbolic link, regardless of its target.
fn is_symlink_path(path: &Path) -> bool {
    path.symlink_metadata()
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(false)
}

fn clear_dir_contents(dir: &Path) -> u64 {
    if is_symlink_path(dir) {
        return 0;
    }
    let mut freed = 0u64;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if let Ok(meta) = path.symlink_metadata() {
            if meta.is_dir() {
                freed += clear_dir_contents(&path);
                let _ = std::fs::remove_dir(&path);
            } else if meta.is_file() {
                if path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(is_protected_cache_file)
                {
                    continue;
                }
                let len = meta.len();
                if std::fs::remove_file(&path).is_ok() {
                    freed += len;
                }
            }
        }
    }
    freed
}

/// Cache file names a media URL can own on disk.
///
/// Mirrors the GUI cache keys (`thumb_<md5>`, `hd_<md5>`, `vid_<md5>` with a
/// `.png` suffix) for both the raw and the jxl-canonical url form. Backup media
/// urls return nothing: their files are pinned and never deletion targets.
pub fn cache_file_names_for_url(url: &str) -> Vec<String> {
    let url = url.trim();
    if url.is_empty() || url.starts_with("backup-media:") {
        return Vec::new();
    }
    let mut hashes: Vec<String> = Vec::new();
    for candidate in [url.to_string(), crate::store::jxl_to_jpg_url(url)] {
        let hash = crate::crypto::md5_hex(&candidate);
        if !hashes.contains(&hash) {
            hashes.push(hash);
        }
    }
    let mut names = Vec::with_capacity(hashes.len() * 3);
    for hash in hashes {
        names.push(format!("thumb_{hash}.png"));
        names.push(format!("hd_{hash}.png"));
        names.push(format!("vid_{hash}.png"));
    }
    names
}

fn cache_names_for_urls(urls: &[String]) -> std::collections::HashSet<String> {
    urls.iter()
        .flat_map(|url| cache_file_names_for_url(url))
        .collect()
}

fn collect_named_files(
    dir: &Path,
    out: &mut std::collections::HashMap<String, Vec<(PathBuf, u64)>>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = path.symlink_metadata() else {
            continue;
        };
        if meta.is_dir() {
            collect_named_files(&path, out);
        } else if meta.is_file() {
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                out.entry(name.to_string())
                    .or_default()
                    .push((path, meta.len()));
            }
        }
    }
}

/// Intersect each thread's SQLite url set with the real cache file listing.
///
/// Sizes are "reclaimable per thread": a file shared by two threads counts in
/// both rows but once in `matched_bytes`, which is what deleting either thread
/// would actually free. Files no url set matches stay on disk and are reported
/// through `unmatched_bytes`.
pub fn compute_thread_media_sizes(
    account_uin: &str,
    thread_urls: &[crate::store::ThreadMediaUrls],
) -> ThreadMediaSizes {
    let mut files: std::collections::HashMap<String, Vec<(PathBuf, u64)>> =
        std::collections::HashMap::new();
    collect_named_files(&cache_dir_for(account_uin), &mut files);
    collect_named_files(&media_account_dir(account_uin), &mut files);
    let total_bytes: u64 = files
        .values()
        .flatten()
        .map(|(_, len)| *len)
        .fold(0u64, u64::saturating_add);
    let mut matched_paths: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    let mut threads = Vec::new();
    for thread in thread_urls {
        let names = cache_names_for_urls(&thread.urls);
        if names.is_empty() {
            continue;
        }
        let mut bytes = 0u64;
        let mut file_count = 0usize;
        for name in &names {
            for (path, len) in files.get(name).into_iter().flatten() {
                bytes = bytes.saturating_add(*len);
                file_count += 1;
                matched_paths.insert(path.clone());
            }
        }
        if bytes == 0 {
            continue;
        }
        threads.push(ThreadMediaSize {
            thread_id: thread.thread_id.clone(),
            thread_name: if thread.thread_name.trim().is_empty() {
                thread.thread_id.clone()
            } else {
                thread.thread_name.clone()
            },
            bytes,
            file_count,
        });
    }
    threads.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.thread_id.cmp(&b.thread_id)));
    let matched_bytes = files
        .values()
        .flatten()
        .filter(|(path, _)| matched_paths.contains(path))
        .map(|(_, len)| *len)
        .fold(0u64, u64::saturating_add);
    ThreadMediaSizes {
        account_uin: account_uin.to_string(),
        threads,
        matched_bytes,
        unmatched_bytes: total_bytes.saturating_sub(matched_bytes),
        computed_at_label: chrono::Local::now().format("%H:%M - %d/%m/%Y").to_string(),
        error: None,
    }
}

fn delete_matched_files_in(
    root: &Path,
    names: &std::collections::HashSet<String>,
) -> (u64, usize) {
    let mut files: std::collections::HashMap<String, Vec<(PathBuf, u64)>> =
        std::collections::HashMap::new();
    collect_named_files(root, &mut files);
    let mut freed = 0u64;
    let mut deleted = 0usize;
    for name in names {
        if is_protected_cache_file(name) {
            continue;
        }
        for (path, len) in files.get(name).into_iter().flatten() {
            if std::fs::remove_file(path).is_ok() {
                freed = freed.saturating_add(*len);
                deleted += 1;
            }
        }
    }
    (freed, deleted)
}

/// Delete only cache files positively matched to `urls`, under the account cache and
/// media trees. Unmatched files, backup media and user download directories are untouched.
pub fn delete_thread_media_files(account_uin: &str, urls: &[String]) -> (u64, usize) {
    let names = cache_names_for_urls(urls);
    if names.is_empty() {
        return (0, 0);
    }
    let mut freed = 0u64;
    let mut deleted = 0usize;
    for root in [cache_dir_for(account_uin), media_account_dir(account_uin)] {
        let (f, d) = delete_matched_files_in(&root, &names);
        freed = freed.saturating_add(f);
        deleted += d;
    }
    (freed, deleted)
}

/// Latest completed per-thread size computation, if any.
pub fn latest_thread_media_sizes() -> Option<ThreadMediaSizes> {
    THREAD_MEDIA_SIZES.lock().ok().and_then(|g| g.clone())
}

/// True while a per-thread size computation or deletion is running.
pub fn is_thread_media_busy() -> bool {
    THREAD_MEDIA_BUSY.load(Ordering::Acquire)
}

/// True while a full cache clear is running.
pub fn is_cache_clear_running() -> bool {
    CACHE_CLEAR_BUSY.load(Ordering::Acquire)
}

/// Take the freed bytes of the last completed cache clear (once).
pub fn take_cache_clear_freed() -> Option<u64> {
    CACHE_CLEAR_FREED.lock().ok().and_then(|mut g| g.take())
}

/// Take the outcome of the last completed per-thread cache deletion (once).
pub fn take_thread_media_delete_result() -> Option<ThreadMediaDeleteResult> {
    LAST_THREAD_MEDIA_DELETE
        .lock()
        .ok()
        .and_then(|mut g| g.take())
}

/// Queue a per-thread media size computation; false when one is already running.
pub fn request_thread_media_sizes(account_uin: &str) -> bool {
    if THREAD_MEDIA_BUSY
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return false;
    }
    let cmd = StorageCmd::ComputeThreadMediaSizes {
        account_uin: account_uin.to_string(),
    };
    let sent = storage_cmd_sender().is_some_and(|tx| tx.send(cmd).is_ok());
    if !sent {
        THREAD_MEDIA_BUSY.store(false, Ordering::Release);
    }
    sent
}

/// Queue deletion of one thread's matched cache files; false when storage work is running.
pub fn request_delete_thread_media_cache(account_uin: &str, thread_id: &str) -> bool {
    if THREAD_MEDIA_BUSY
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return false;
    }
    let cmd = StorageCmd::DeleteThreadMediaCache {
        account_uin: account_uin.to_string(),
        thread_id: thread_id.to_string(),
    };
    let sent = storage_cmd_sender().is_some_and(|tx| tx.send(cmd).is_ok());
    if !sent {
        THREAD_MEDIA_BUSY.store(false, Ordering::Release);
    }
    sent
}

/// Queue a full cache clear; false when one is already running.
pub fn request_clear_all_caches() -> bool {
    if CACHE_CLEAR_BUSY
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return false;
    }
    let sent = storage_cmd_sender().is_some_and(|tx| tx.send(StorageCmd::ClearAllCaches).is_ok());
    if !sent {
        CACHE_CLEAR_BUSY.store(false, Ordering::Release);
    }
    sent
}

fn storage_cmd_sender() -> Option<std::sync::mpsc::Sender<StorageCmd>> {
    if let Ok(guard) = STORAGE_CMD_TX.read() {
        if let Some(tx) = guard.as_ref() {
            return Some(tx.clone());
        }
    }
    let mut guard = STORAGE_CMD_TX.write().ok()?;
    if let Some(tx) = guard.as_ref() {
        return Some(tx.clone());
    }
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("storage-maintenance".into())
        .spawn(move || {
            while let Ok(cmd) = rx.recv() {
                run_storage_cmd(cmd);
            }
        })
        .ok()?;
    *guard = Some(tx.clone());
    Some(tx)
}

fn run_storage_cmd(cmd: StorageCmd) {
    match cmd {
        StorageCmd::ComputeThreadMediaSizes { account_uin } => {
            run_compute_thread_media_sizes(&account_uin);
        }
        StorageCmd::DeleteThreadMediaCache {
            account_uin,
            thread_id,
        } => {
            run_delete_thread_media_cache(&account_uin, &thread_id);
        }
        StorageCmd::ClearAllCaches => {
            let freed = clear_all_caches();
            trigger_scan();
            if let Ok(mut slot) = CACHE_CLEAR_FREED.lock() {
                let previous = slot.take().unwrap_or(0);
                *slot = Some(previous.saturating_add(freed));
            }
            CACHE_CLEAR_BUSY.store(false, Ordering::Release);
        }
    }
}

fn publish_thread_media_sizes(result: ThreadMediaSizes) {
    if let Ok(mut slot) = THREAD_MEDIA_SIZES.lock() {
        *slot = Some(result);
    }
}

/// Publish the outcome of one thread cache deletion so the UI can tell a real
/// zero-file cleanup apart from a deletion that never ran.
fn publish_thread_media_delete_result(
    thread_id: &str,
    freed_bytes: u64,
    deleted_files: usize,
    error: Option<String>,
) {
    if let Ok(mut slot) = LAST_THREAD_MEDIA_DELETE.lock() {
        *slot = Some(ThreadMediaDeleteResult {
            thread_id: thread_id.to_string(),
            freed_bytes,
            deleted_files,
            error,
        });
    }
}

fn thread_media_error(message: &str) -> ThreadMediaSizes {
    ThreadMediaSizes {
        error: Some(message.to_string()),
        computed_at_label: chrono::Local::now().format("%H:%M - %d/%m/%Y").to_string(),
        ..Default::default()
    }
}

fn run_compute_thread_media_sizes(account_uin: &str) {
    if account_uin.is_empty() {
        publish_thread_media_sizes(thread_media_error("Chưa đăng nhập tài khoản"));
        THREAD_MEDIA_BUSY.store(false, Ordering::Release);
        return;
    }
    let db = crate::store::db_path_for_account(account_uin);
    if !Path::new(&db).is_file() {
        publish_thread_media_sizes(thread_media_error("Chưa có cơ sở dữ liệu hội thoại"));
        THREAD_MEDIA_BUSY.store(false, Ordering::Release);
        return;
    }
    let loaded = crate::chat::with_account_storage_lock(|| {
        crate::store::MessageStore::open_no_migrate(&db)
            .ok()
            .map(|store| store.media_urls_by_thread())
    });
    match loaded {
        Some(Ok(thread_urls)) => {
            publish_thread_media_sizes(compute_thread_media_sizes(account_uin, &thread_urls));
        }
        Some(Err(err)) => {
            publish_thread_media_sizes(thread_media_error(&format!(
                "Không đọc được dữ liệu hội thoại: {err}"
            )));
        }
        None => {
            publish_thread_media_sizes(thread_media_error("Không mở được cơ sở dữ liệu hội thoại"));
        }
    }
    THREAD_MEDIA_BUSY.store(false, Ordering::Release);
}

fn run_delete_thread_media_cache(account_uin: &str, thread_id: &str) {
    if account_uin.is_empty() || thread_id.is_empty() {
        publish_thread_media_sizes(thread_media_error("Chưa đăng nhập tài khoản"));
        publish_thread_media_delete_result(
            thread_id,
            0,
            0,
            Some("Chưa đăng nhập tài khoản".to_string()),
        );
        THREAD_MEDIA_BUSY.store(false, Ordering::Release);
        return;
    }
    let db = crate::store::db_path_for_account(account_uin);
    if !Path::new(&db).is_file() {
        publish_thread_media_sizes(thread_media_error("Chưa có cơ sở dữ liệu hội thoại"));
        publish_thread_media_delete_result(
            thread_id,
            0,
            0,
            Some("Chưa có cơ sở dữ liệu hội thoại".to_string()),
        );
        THREAD_MEDIA_BUSY.store(false, Ordering::Release);
        return;
    }
    let loaded = crate::chat::with_account_storage_lock(|| {
        let store = crate::store::MessageStore::open_no_migrate(&db).ok()?;
        let urls = store.media_urls_for_thread(thread_id);
        let all = store.media_urls_by_thread().ok();
        Some((urls, all))
    });
    let mut freed = 0u64;
    let mut deleted = 0usize;
    let mut delete_error: Option<String> = None;
    match &loaded {
        Some((Ok(urls), _)) => {
            let (f, d) = delete_thread_media_files(account_uin, urls);
            freed = f;
            deleted = d;
        }
        Some((Err(err), _)) => {
            delete_error = Some(format!("Không đọc được dữ liệu hội thoại: {err}"));
        }
        None => {
            delete_error = Some("Không mở được cơ sở dữ liệu hội thoại".to_string());
        }
    }
    match loaded {
        Some((_, Some(thread_urls))) => {
            publish_thread_media_sizes(compute_thread_media_sizes(account_uin, &thread_urls));
        }
        _ => {
            let message = delete_error
                .clone()
                .unwrap_or_else(|| "Không đọc được dữ liệu hội thoại".to_string());
            publish_thread_media_sizes(thread_media_error(&message));
        }
    }
    publish_thread_media_delete_result(thread_id, freed, deleted, delete_error);
    trigger_scan();
    THREAD_MEDIA_BUSY.store(false, Ordering::Release);
}

pub fn is_scanning() -> bool {
    SCAN_IN_PROGRESS.load(Ordering::Acquire)
}

pub fn latest_snapshot() -> Option<StorageSnapshot> {
    LATEST_SNAPSHOT.lock().ok().and_then(|g| g.clone())
}

/// Trigger a background disk scan if none is currently running.
pub fn trigger_scan() {
    if SCAN_IN_PROGRESS
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    std::thread::spawn(|| {
        let snap = compute_snapshot();
        if let Ok(mut guard) = LATEST_SNAPSHOT.lock() {
            *guard = Some(snap);
        }
        SCAN_IN_PROGRESS.store(false, Ordering::Release);
    });
}

fn compute_snapshot() -> StorageSnapshot {
    let root = storage_root();
    let _ = std::fs::create_dir_all(root.join("media"));
    let _ = std::fs::create_dir_all(root.join("cache"));

    let active = crate::account_manager::active_uin();
    if !active.is_empty() {
        let _ = ensure_media_account_dir(&active);
    }

    let drive_label = extract_drive_label(&root);
    let (disk_total_bytes, disk_free_bytes) = disk_space_for_path(&root).unwrap_or((0, 0));

    // 1. Media breakdown across all accounts under `<storage_root>/media`
    let mut media_photos_bytes = 0u64;
    let mut media_videos_bytes = 0u64;
    let mut media_files_bytes = 0u64;
    let mut media_voices_bytes = 0u64;
    let mut media_other_bytes = 0u64;

    let m_root = root.join("media");
    if let Ok(acc_entries) = std::fs::read_dir(&m_root) {
        for acc in acc_entries.flatten() {
            let acc_path = acc.path();
            if acc_path.is_dir() {
                if let Ok(sub_entries) = std::fs::read_dir(&acc_path) {
                    for sub in sub_entries.flatten() {
                        let sp = sub.path();
                        let name = sub.file_name().to_string_lossy().to_ascii_lowercase();
                        if sp.is_dir() {
                            let sz = dir_size(&sp);
                            match name.as_str() {
                                "photos" => media_photos_bytes += sz,
                                "videos" => media_videos_bytes += sz,
                                "files" => media_files_bytes += sz,
                                "voices" => media_voices_bytes += sz,
                                _ => media_other_bytes += sz,
                            }
                        } else if let Ok(meta) = sp.symlink_metadata() {
                            if meta.is_file() {
                                media_other_bytes += meta.len();
                            }
                        }
                    }
                }
            } else if let Ok(meta) = acc_path.symlink_metadata() {
                if meta.is_file() {
                    media_other_bytes += meta.len();
                }
            }
        }
    }

    let media_total_bytes = media_photos_bytes
        + media_videos_bytes
        + media_files_bytes
        + media_voices_bytes
        + media_other_bytes;

    let mut cache_bytes = dir_size(&root.join("cache"));
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    cache_bytes += dir_size(&cwd.join("stickers_cache"));
    if let Ok(entries) = std::fs::read_dir(cwd.join("accounts")) {
        for entry in entries.flatten() {
            let legacy_mc = entry.path().join("media_cache");
            if legacy_mc.is_dir() {
                cache_bytes += dir_size(&legacy_mc);
            }
        }
    }

    // 3. System data size (SQLite DBs, WAL/SHM, sessions, configs, sync keys)
    let mut system_bytes = 0u64;
    if let Ok(entries) = std::fs::read_dir(&cwd) {
        for entry in entries.flatten() {
            let p = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if let Ok(meta) = p.symlink_metadata() {
                if meta.is_file()
                    && (name.ends_with(".db")
                        || name.ends_with(".db-wal")
                        || name.ends_with(".db-shm")
                        || name.ends_with(".sqlite")
                        || name.ends_with(".json"))
                {
                    system_bytes += meta.len();
                }
            }
        }
    }
    if let Ok(entries) = std::fs::read_dir(cwd.join("accounts")) {
        for entry in entries.flatten() {
            let p = entry.path();
            if let Ok(meta) = p.symlink_metadata() {
                if meta.is_file() {
                    system_bytes += meta.len();
                } else if meta.is_dir() {
                    // Count account dir excluding legacy `media_cache` (already counted in cache)
                    if let Ok(sub) = std::fs::read_dir(&p) {
                        for item in sub.flatten() {
                            if item.file_name() == "media_cache" {
                                continue;
                            }
                            let ip = item.path();
                            if ip.is_dir() {
                                system_bytes += dir_size(&ip);
                            } else if let Ok(im) = ip.symlink_metadata() {
                                if im.is_file() {
                                    system_bytes += im.len();
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let zalo_total_bytes = media_total_bytes + cache_bytes + system_bytes;
    let updated_at_label = chrono::Local::now().format("%H:%M - %d/%m/%Y").to_string();

    StorageSnapshot {
        storage_root: root,
        drive_label,
        disk_total_bytes,
        disk_free_bytes,
        media_photos_bytes,
        media_videos_bytes,
        media_files_bytes,
        media_voices_bytes,
        media_other_bytes,
        media_total_bytes,
        cache_bytes,
        system_bytes,
        zalo_total_bytes,
        updated_at_label,
    }
}

fn dir_size(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let p = entry.path();
        if let Ok(meta) = p.symlink_metadata() {
            if meta.is_dir() {
                total += dir_size(&p);
            } else if meta.is_file() {
                total += meta.len();
            }
        }
    }
    total
}

fn extract_drive_label(path: &Path) -> String {
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let s = resolved.to_string_lossy();
    let clean = s.strip_prefix(r"\\?\").unwrap_or(&s);
    if clean.len() >= 2 && clean.as_bytes()[1] == b':' {
        return format!("({}:)", (clean.as_bytes()[0] as char).to_ascii_uppercase());
    }
    format!("({})", path.display())
}

fn disk_space_for_path(path: &Path) -> Option<(u64, u64)> {
    let target = if path.exists() {
        path.to_path_buf()
    } else {
        path.parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    };
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetDiskFreeSpaceExW(
                lp_directory_name: *const u16,
                lp_free_bytes_available_to_caller: *mut u64,
                lp_total_number_of_bytes: *mut u64,
                lp_total_number_of_free_bytes: *mut u64,
            ) -> i32;
        }
        use std::os::windows::ffi::OsStrExt;
        let mut wide: Vec<u16> = target.as_os_str().encode_wide().collect();
        wide.push(0);
        let mut free_avail = 0u64;
        let mut total = 0u64;
        let mut total_free = 0u64;
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut free_avail,
                &mut total,
                &mut total_free,
            )
        };
        if ok != 0 && total > 0 {
            return Some((total, free_avail));
        }
        None
    }
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let c_path = CString::new(target.as_os_str().as_bytes()).ok()?;
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } == 0 {
            let frsize = if stat.f_frsize > 0 {
                stat.f_frsize as u64
            } else {
                stat.f_bsize as u64
            };
            let total = (stat.f_blocks as u64).saturating_mul(frsize);
            let free = (stat.f_bavail as u64).saturating_mul(frsize);
            if total > 0 {
                return Some((total, free));
            }
        }
        None
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = target;
        None
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.1} GB", b / GB)
    } else if bytes >= 10 * 1024 * 1024 {
        format!("{:.0} MB", b / MB)
    } else if bytes >= 1024 * 1024 {
        format!("{:.1} MB", b / MB)
    } else if bytes >= 1024 {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

pub fn normalize_windows_explorer_path(path: &str) -> Option<String> {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed.contains('"') || trimmed.contains('\0') {
        return None;
    }
    let replaced = trimmed.replace('/', "\\");
    let stripped = if let Some(unc) = replaced.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(rest) = replaced.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        replaced
    };
    let clean = if stripped.len() > 3 {
        stripped.trim_end_matches('\\').to_string()
    } else {
        stripped
    };
    if clean.is_empty() {
        None
    } else {
        Some(clean)
    }
}

pub fn windows_explorer_select_arg(path: &str) -> Option<String> {
    normalize_windows_explorer_path(path).map(|clean| format!("/select,\"{clean}\""))
}

pub fn try_open_in_file_manager(path: &Path) -> Result<(), String> {
    let _ = std::fs::create_dir_all(path);
    #[cfg(target_os = "windows")]
    let res = {
        let target = normalize_windows_explorer_path(&path.to_string_lossy())
            .unwrap_or_else(|| path.to_string_lossy().into_owned());
        std::process::Command::new("explorer").arg(target).spawn()
    };
    #[cfg(target_os = "macos")]
    let res = std::process::Command::new("open").arg(path).spawn();
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let res = std::process::Command::new("xdg-open").arg(path).spawn();
    res.map(|_| ())
        .map_err(|e| format!("Không thể mở thư mục ({}): {e}", path.display()))
}

pub fn open_in_file_manager(path: &Path) {
    let _ = try_open_in_file_manager(path);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn unique_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ctdozlite_part_test_{}_{}_{}",
            tag,
            std::process::id(),
            crate::login::unix_now()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn unique_temp_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ctdozlite-storage-test-{}-{}-{tag}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn finalize_part_file_renames_to_the_first_free_name() {
        let dir = unique_dir("finalize");
        std::fs::write(dir.join("report.pdf"), b"old").unwrap();
        let part = dir.join("zalo-download-1.part");
        std::fs::write(&part, b"new").unwrap();

        let (name, path) = finalize_part_file(&dir, "report.pdf", &part).unwrap();
        assert_eq!(name, "report (1).pdf");
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert!(!part.exists());
        assert_eq!(std::fs::read(dir.join("report.pdf")).unwrap(), b"old");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancellable_copy_removes_the_destination_when_cancelled() {
        let dir = unique_dir("copy-cancel");
        let src = dir.join("source.bin");
        std::fs::write(&src, vec![7u8; 256 * 1024]).unwrap();
        let target = dir.join("target");
        let target_str = target.to_str().unwrap().to_string();
        let generation = crate::media_resources::RequestGeneration::default();
        generation.cancel();

        let res = copy_file_to_user_download_dir_cancellable(
            &src,
            &target_str,
            "copy.bin",
            &generation,
            0,
            |_, _| {},
        );
        assert_eq!(res.unwrap_err(), DOWNLOAD_CANCELLED_MSG);
        let leftovers: Vec<_> = std::fs::read_dir(&target)
            .map(|entries| entries.flatten().collect())
            .unwrap_or_default();
        assert!(leftovers.is_empty(), "cancelled copy must not leave files");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cache_file_names_mirror_gui_keys_and_skip_backup_urls() {
        let url = "https://photo-stal-zadn.zdn.vn/jxl/abc.jpg";
        let names = cache_file_names_for_url(url);
        assert!(names.contains(&format!("{}.png", crate::gui::thumb_cache_key(url))));
        assert!(names.contains(&format!("{}.png", crate::gui::hd_cache_key(url))));
        assert!(names.contains(&format!("vid_{}.png", crate::crypto::md5_hex(url))));
        assert!(cache_file_names_for_url("backup-media:7").is_empty());
        assert!(cache_file_names_for_url("  ").is_empty());
    }

    #[test]
    fn delete_only_touches_positively_matched_cache_files() {
        let dir = unique_temp_dir("delete");
        let url = "https://cdn.example/photo/only.jpg";
        let matched = cache_file_names_for_url(url);
        let matched_name = matched.first().unwrap().clone();
        let unmatched_name = "thumb_ffffffffffffffffffffffffffffffff.png".to_string();
        let backup_name = "thumb_backup_3_ffffffffffffffffffffffffffffffff.png".to_string();
        for name in [&matched_name, &unmatched_name, &backup_name] {
            std::fs::write(dir.join(name), vec![7u8; 16]).unwrap();
        }

        let mut names: std::collections::HashSet<String> = matched.into_iter().collect();
        names.insert(backup_name.clone());
        let (freed, deleted) = delete_matched_files_in(&dir, &names);

        assert_eq!(deleted, 1);
        assert_eq!(freed, 16);
        assert!(!dir.join(&matched_name).exists());
        assert!(dir.join(&unmatched_name).exists());
        assert!(dir.join(&backup_name).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_dir_contents_preserves_protected_backup_files() {
        let dir = unique_temp_dir("clear-protected");
        let protected_top = "thumb_backup_3_ffffffffffffffffffffffffffffffff.png";
        let normal_top = "hd_ffffffffffffffffffffffffffffffff.png";
        let protected_sub = "hd_backup_7_0123456789abcdef0123456789abcdef.png";
        let normal_sub = "vid_0123456789abcdef0123456789abcdef.png";
        std::fs::write(dir.join(protected_top), vec![7u8; 16]).unwrap();
        std::fs::write(dir.join(normal_top), vec![7u8; 16]).unwrap();
        let sub = dir.join("nested");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join(protected_sub), vec![7u8; 8]).unwrap();
        std::fs::write(sub.join(normal_sub), vec![7u8; 8]).unwrap();

        let freed = clear_dir_contents(&dir);

        assert_eq!(freed, 24);
        assert!(dir.join(protected_top).exists());
        assert!(!dir.join(normal_top).exists());
        assert!(sub.join(protected_sub).exists());
        assert!(!sub.join(normal_sub).exists());
        let _ = std::fs::remove_dir(&sub);
        assert!(sub.exists(), "directory holding a protected survivor must stay");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn backup_media_files_are_pinned_from_prune() {
        assert!(is_protected_cache_file(
            "hd_backup_12_0123456789abcdef0123456789abcdef.png"
        ));
        assert!(!is_protected_cache_file(
            "hd_0123456789abcdef0123456789abcdef.png"
        ));
    }
}
