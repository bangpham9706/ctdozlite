//! Composer attachment queue: native multi-file / folder pickers, clipboard file lists and
//! thumbnail preparation for the pending-attachment strip above the composer.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use eframe::egui;

use crate::chat::{SendAttachmentItem, SendKind};

/// Upper bound on queued attachments, matching the official Zalo PC composer limit.
pub const MAX_PENDING_ATTACHMENTS: usize = 50;

/// Longest edge (px) of the decoded preview kept for each queued image.
const THUMB_EDGE: u32 = 128;

/// Which native dialog the attach controls open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickMode {
    /// Multi-select dialog filtered to image types.
    Images,
    /// Multi-select dialog for any file type.
    Files,
    /// Folder dialog; every visible top-level file inside it is queued.
    Folder,
}

/// A file ready to be queued, with an optional decoded preview produced off the UI thread.
pub struct PreparedAttachment {
    pub path: PathBuf,
    /// `(width, height, thumbnail)` when the file decodes as an image.
    pub preview: Option<(u32, u32, egui::ColorImage)>,
}

/// A file waiting in the composer strip until the user presses Enter.
pub struct PendingAttachment {
    pub path: PathBuf,
    /// Original pixel size for images.
    pub dims: Option<(u32, u32)>,
    pub thumb: Option<egui::TextureHandle>,
}

/// Result of resolving a pick or paste into queueable files.
pub struct PreparedBatch {
    pub items: Vec<PreparedAttachment>,
    /// Files dropped because the batch exceeded [`MAX_PENDING_ATTACHMENTS`].
    pub truncated: usize,
    /// Files refused by the queue-time preflight, with their Vietnamese
    /// reason. Carried with the batch (not in a process global) so a daemon
    /// that prepared it can hand them back to the viewer over IPC.
    pub rejected: Vec<RejectedAttachment>,
}

/// Extensions the receive path treats as images are sent as photos too.
pub fn is_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| crate::chat::attachment_family(e) == crate::chat::AttachmentFamily::Image)
}

pub fn is_video_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| crate::chat::attachment_family(e) == crate::chat::AttachmentFamily::Video)
}

/// Still-photo types Zalo groups into an album; GIFs are sent standalone like Zalo Web.
fn is_album_photo(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .is_some_and(|e| matches!(e.as_str(), "png" | "jpg" | "jpeg" | "webp" | "bmp"))
}

/// Resolve the upload kind for `path`: an explicit override wins, otherwise the
/// extension decides exactly as the historical send path did.
pub fn effective_send_kind(path: &Path, kind: SendKind) -> SendKind {
    match kind {
        SendKind::Auto if is_image_path(path) => SendKind::Photo,
        SendKind::Auto if is_video_path(path) => SendKind::Video,
        SendKind::Auto => SendKind::File,
        explicit => explicit,
    }
}

/// Whether `path` joins a photo album: a still-photo extension sent as a photo.
fn is_album_member(path: &Path, kind: SendKind) -> bool {
    is_album_photo(path) && effective_send_kind(path, kind) == SendKind::Photo
}

/// Index order that moves album members together to the first member's position.
fn album_index_order(members: &[bool]) -> Vec<usize> {
    let order: Vec<usize> = (0..members.len()).collect();
    if members.iter().filter(|&&m| m).count() < 2 {
        return order;
    }
    let Some(first) = members.iter().position(|&m| m) else {
        return order;
    };
    let (photos, others): (Vec<usize>, Vec<usize>) =
        order.into_iter().partition(|&idx| members[idx]);
    let mut others = others.into_iter();
    let mut out: Vec<usize> = others.by_ref().take(first).collect();
    out.extend(photos);
    out.extend(others);
    out
}

/// Reorder `items` so that position `i` receives `items[order[i]]`; `order` must be a
/// permutation, anything else only shortens the result.
fn reorder_by_indices<T>(items: Vec<T>, order: &[usize]) -> Vec<T> {
    let mut slots: Vec<Option<T>> = items.into_iter().map(Some).collect();
    let mut out: Vec<T> = Vec::with_capacity(slots.len());
    for &idx in order {
        match slots.get_mut(idx).and_then(|slot| slot.take()) {
            Some(item) => out.push(item),
            None => return out,
        }
    }
    out
}

/// For each path, its `(index, total)` slot in the album, or `None` when it is sent
/// standalone. An album forms only when at least two still photos are queued.
#[cfg_attr(not(test), allow(dead_code))]
pub fn plan_album_slots(paths: &[PathBuf]) -> Vec<Option<(u32, u32)>> {
    let members: Vec<bool> = paths.iter().map(|p| is_album_photo(p)).collect();
    album_slots(&members)
}

/// [`plan_album_slots`] honouring each item's send-kind override.
pub fn plan_album_slots_for(items: &[SendAttachmentItem]) -> Vec<Option<(u32, u32)>> {
    let members: Vec<bool> = items
        .iter()
        .map(|it| is_album_member(&it.path, it.kind))
        .collect();
    album_slots(&members)
}

fn album_slots(members: &[bool]) -> Vec<Option<(u32, u32)>> {
    let total = members.iter().filter(|&&m| m).count();
    if total < 2 {
        return vec![None; members.len()];
    }
    let total = total as u32;
    let mut next = 0u32;
    members
        .iter()
        .map(|&member| {
            member.then(|| {
                let slot = next;
                next += 1;
                (slot, total)
            })
        })
        .collect()
}

/// Reorder a queue so its album photos are sent back to back, starting where the first one
/// was queued; everything else keeps its relative order. Album members must be consecutive
/// in the conversation to render as one grid, so a document or GIF queued between two photos
/// is sent right after the album instead of splitting it.
#[cfg_attr(not(test), allow(dead_code))]
pub fn album_send_order(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let members: Vec<bool> = paths.iter().map(|p| is_album_photo(p)).collect();
    let order = album_index_order(&members);
    reorder_by_indices(paths, &order)
}

/// [`album_send_order`] honouring each item's send-kind override.
pub fn album_send_order_for(items: Vec<SendAttachmentItem>) -> Vec<SendAttachmentItem> {
    let members: Vec<bool> = items
        .iter()
        .map(|it| is_album_member(&it.path, it.kind))
        .collect();
    let order = album_index_order(&members);
    reorder_by_indices(items, &order)
}

/// Send-kind overrides picked on the pending-attachment tiles, keyed by queued path.
///
/// `PendingAttachment` lives in gui.rs, outside this slice's exclusive files, so the
/// override cannot be a field of the queued item yet. Entries are pruned whenever the
/// composer queue is drained, cleared or an item is removed.
static PENDING_SEND_KINDS: LazyLock<Mutex<std::collections::HashMap<PathBuf, SendKind>>> =
    LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

/// Monotonic id source for send items; the progress seam keys on it.
static NEXT_ATTACHMENT_ITEM_ID: AtomicU64 = AtomicU64::new(1);

/// Fresh composer-local id for one send item.
pub fn next_attachment_item_id() -> u64 {
    NEXT_ATTACHMENT_ITEM_ID.fetch_add(1, Ordering::Relaxed)
}

fn pending_kinds() -> std::sync::MutexGuard<'static, std::collections::HashMap<PathBuf, SendKind>>
{
    PENDING_SEND_KINDS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Override chosen for `path`; [`SendKind::Auto`] when none was picked.
pub fn pending_send_kind(path: &Path) -> SendKind {
    pending_kinds().get(path).copied().unwrap_or_default()
}

/// Set or clear ([`SendKind::Auto`]) the override for `path`.
pub fn set_pending_send_kind(path: &Path, kind: SendKind) {
    let mut kinds = pending_kinds();
    if kind == SendKind::Auto {
        kinds.remove(path);
    } else {
        kinds.insert(path.to_path_buf(), kind);
    }
}

/// Drop the override of one removed or sent item.
pub fn forget_pending_send_kind(path: &Path) {
    pending_kinds().remove(path);
}

/// Drop every override not in `live`, the paths still queued.
pub fn retain_pending_send_kinds(live: &[PathBuf]) {
    pending_kinds().retain(|path, _| live.contains(path));
}

/// Long edge (px) kept when a photo is recompressed for a non-HD send.
const NON_HD_MAX_EDGE: u32 = 1920;

/// JPEG quality of the non-HD recompressed photo.
const NON_HD_JPEG_QUALITY: u8 = 82;

/// Decode dimension bound for a photo picked for a non-HD send.
///
/// Full-size phone photos legitimately exceed [`NON_HD_MAX_EDGE`] source
/// dimensions before the downscale, so the bound allows those sources while
/// rejecting header claims beyond the copy path's accepted source size.
const NON_HD_DECODE_MAX_DIM: u32 = 8000;

/// Strict `image::Limits` for the non-HD decode: [`NON_HD_DECODE_MAX_DIM`]
/// per side and eight bytes per pixel of allocation, capped at the `image`
/// crate's 512 MiB default allocation bound.
fn non_hd_decode_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(NON_HD_DECODE_MAX_DIM);
    limits.max_image_height = Some(NON_HD_DECODE_MAX_DIM);
    limits.max_alloc = Some(
        (u64::from(NON_HD_DECODE_MAX_DIM) * u64::from(NON_HD_DECODE_MAX_DIM) * 8)
            .min(512 * 1024 * 1024),
    );
    limits
}

/// 128 bits of OS CSPRNG entropy rendered as lowercase hex.
fn non_hd_random_hex() -> Option<String> {
    let mut entropy = [0u8; 16];
    getrandom::fill(&mut entropy).ok()?;
    let mut hex = String::with_capacity(32);
    for byte in entropy {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Some(hex)
}

/// Private temp path for one recompressed photo inside the app cache
/// directory: an unpredictable CSPRNG component replaces the former
/// predictable pid-plus-timestamp name in the shared system temp directory.
fn non_hd_temp_path(
    cache_dir: &Path,
    stem: &str,
    item_id: u64,
    random_hex: &str,
) -> PathBuf {
    cache_dir.join(format!("{stem}_nonhd_{item_id}_{random_hex}.jpg"))
}

/// Write one encoded JPEG to a fresh committed private file under `cache_dir`.
///
/// Retries with a fresh CSPRNG component when creation collides; the partial
/// file is exclusive (`create_new`, mode `0600` on Unix) and is removed on
/// every uncommitted drop, so no symlink in a shared directory is followed.
fn write_non_hd_temp(
    cache_dir: &Path,
    stem: &str,
    item_id: u64,
    jpeg: &[u8],
) -> Option<PathBuf> {
    for _ in 0..8 {
        let random_hex = non_hd_random_hex()?;
        let destination = non_hd_temp_path(cache_dir, stem, item_id, &random_hex);
        let mut file = match crate::media_resources::AtomicPrivateFile::create(
            &destination,
            &random_hex,
        ) {
            Ok(file) => file,
            Err(_) => continue,
        };
        file.write_all(jpeg).ok()?;
        file.commit().ok()?;
        return Some(destination);
    }
    None
}

/// Recompress a photo for a non-HD send into a private temporary JPEG under
/// the app media cache directory.
///
/// Returns the temp path plus the before/after byte sizes, or `None` when the file is
/// not a recompressible still photo, decoding fails, or the result would not be smaller.
/// Blocking: call from a worker thread, and remove the temp file after the upload.
pub fn recompress_non_hd(path: &Path, item_id: u64) -> Option<(PathBuf, u64, u64)> {
    recompress_non_hd_in(path, item_id, &crate::account_manager::ensure_media_cache_dir())
}

/// [`recompress_non_hd`] with an explicit cache directory for its temp file.
fn recompress_non_hd_in(
    path: &Path,
    item_id: u64,
    cache_dir: &Path,
) -> Option<(PathBuf, u64, u64)> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    if !matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "bmp") {
        return None;
    }
    let before = std::fs::metadata(path).ok()?.len();
    let (header_width, header_height) = image::ImageReader::open(path)
        .ok()?
        .into_dimensions()
        .ok()?;
    if header_width > NON_HD_DECODE_MAX_DIM || header_height > NON_HD_DECODE_MAX_DIM {
        return None;
    }
    let mut reader = image::ImageReader::open(path).ok()?;
    reader.limits(non_hd_decode_limits());
    let image = reader.decode().ok()?;
    let (width, height) = (image.width(), image.height());
    let long_edge = width.max(height);
    let image = if long_edge > NON_HD_MAX_EDGE {
        let scale = f64::from(NON_HD_MAX_EDGE) / f64::from(long_edge);
        image.resize(
            (f64::from(width) * scale).round().max(1.0) as u32,
            (f64::from(height) * scale).round().max(1.0) as u32,
            image::imageops::FilterType::Triangle,
        )
    } else {
        image
    };
    let rgb = image.to_rgb8();
    let mut jpeg = Vec::new();
    {
        let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(
            std::io::Cursor::new(&mut jpeg),
            NON_HD_JPEG_QUALITY,
        );
        encoder.encode_image(&rgb).ok()?;
    }
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("photo");
    let out = write_non_hd_temp(cache_dir, stem, item_id, &jpeg)?;
    let after = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
    if after == 0 || after >= before {
        let _ = std::fs::remove_file(&out);
        return None;
    }
    Some((out, before, after))
}

/// Split a Win32 `GetOpenFileNameW` multi-select buffer into absolute paths.
///
/// With `OFN_ALLOWMULTISELECT | OFN_EXPLORER` the buffer is either one full path
/// (`C:\a\b.png\0\0`) or the directory followed by bare names (`C:\a\0b.png\0c.png\0\0`).
/// Only the Win32 dialog produces this format; tests exercise it on every platform.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn parse_multiselect_buffer(buf: &[u16]) -> Vec<PathBuf> {
    let mut parts: Vec<String> = Vec::new();
    for chunk in buf.split(|&c| c == 0) {
        if chunk.is_empty() {
            break;
        }
        parts.push(String::from_utf16_lossy(chunk));
    }
    match parts.len() {
        0 => Vec::new(),
        1 => vec![PathBuf::from(parts.remove(0))],
        _ => {
            let dir = PathBuf::from(parts.remove(0));
            parts.into_iter().map(|name| dir.join(name)).collect()
        }
    }
}

/// Split newline-separated dialog output (zenity, kdialog, osascript) into paths.
#[cfg_attr(windows, allow(dead_code))]
pub fn parse_line_paths(stdout: &str) -> Vec<PathBuf> {
    stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(PathBuf::from)
        .collect()
}

/// Parse a `text/uri-list` clipboard payload into local file paths, skipping comments,
/// non-`file://` URIs and undecodable entries.
#[cfg_attr(any(windows, target_os = "macos"), allow(dead_code))]
pub fn parse_uri_list(payload: &str) -> Vec<PathBuf> {
    payload
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| l.strip_prefix("file://"))
        .map(|rest| {
            // `file://host/path` → drop the authority; `file:///path` has an empty one.
            match rest.find('/') {
                Some(idx) => &rest[idx..],
                None => rest,
            }
        })
        .filter_map(percent_decode)
        .map(PathBuf::from)
        .collect()
}

/// Decode `%XX` escapes in a URI path; `None` on a malformed escape or non-UTF-8 result.
#[cfg_attr(any(windows, target_os = "macos"), allow(dead_code))]
fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = s.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// List the visible, non-empty regular files directly inside `dir`, sorted by name
/// (case-insensitive). Subfolders are not descended into.
///
/// # Errors
/// Returns an error when `dir` cannot be read.
pub fn list_folder_files(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut files: Vec<PathBuf> = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        let hidden_name = entry.file_name().to_string_lossy().starts_with('.');
        if hidden_name {
            continue;
        }
        // `fs::metadata` follows symlinks so linked files are included like Explorer does.
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() || meta.len() == 0 || is_os_hidden(&meta) {
            continue;
        }
        files.push(path);
    }
    files.sort_by_key(|p| {
        p.file_name()
            .map(|n| n.to_string_lossy().to_lowercase())
            .unwrap_or_default()
    });
    Ok(files)
}

/// Whether Explorer hides this entry (hidden or system attribute).
#[cfg(windows)]
fn is_os_hidden(meta: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
    const FILE_ATTRIBUTE_SYSTEM: u32 = 0x4;
    meta.file_attributes() & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM) != 0
}

/// Unix has no hidden attribute; dot-files are filtered by name instead.
#[cfg(not(windows))]
fn is_os_hidden(_meta: &std::fs::Metadata) -> bool {
    false
}

/// Append `incoming` to `queue`, skipping paths already queued and anything beyond
/// `capacity`. Returns `(added, rejected)`.
pub fn merge_into_queue(
    queue: &mut Vec<PathBuf>,
    incoming: Vec<PathBuf>,
    capacity: usize,
) -> (usize, usize) {
    let mut added = 0;
    let mut rejected = 0;
    for path in incoming {
        if queue.contains(&path) {
            continue;
        }
        if queue.len() >= capacity {
            rejected += 1;
            continue;
        }
        queue.push(path);
        added += 1;
    }
    (added, rejected)
}

/// Assumed largest file the composer accepts before upload.
///
/// No Zalo server limit was found in-tree (no endpoint or config constant carries
/// one), so this is a local preflight guard only: it is NOT a verified server limit
/// and a server rejection remains the ultimate gate. Chosen conservatively at 1 GiB;
/// revisit once a real limit is probed.
pub const MAX_UPLOAD_BYTES: u64 = 1024 * 1024 * 1024;

/// One file refused by the queue-time preflight, with the Vietnamese reason to show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RejectedAttachment {
    pub path: PathBuf,
    pub reason: String,
}

impl RejectedAttachment {
    /// Toast text for the composer, in Vietnamese.
    pub fn toast_vi(&self) -> String {
        let name = self
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.path.display().to_string());
        format!("⚠️ Bỏ qua '{name}': {}", self.reason)
    }
}

/// Validate one file for the composer queue before any upload starts.
///
/// Returns the file size on success.
///
/// # Errors
/// Returns a Vietnamese reason when the file cannot be read, is empty, is not a
/// regular file, or exceeds [`MAX_UPLOAD_BYTES`].
pub fn preflight_file(path: &Path) -> Result<u64, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("không đọc được tệp ({e})"))?;
    if !meta.is_file() {
        return Err("loại tệp không hỗ trợ (chỉ gửi được tệp thường)".to_string());
    }
    let size = meta.len();
    if size == 0 {
        return Err("tệp rỗng (0 byte)".to_string());
    }
    if size > MAX_UPLOAD_BYTES {
        return Err(format!(
            "tệp quá lớn ({} > giới hạn tạm {})",
            crate::chat::format_file_size(size),
            crate::chat::format_file_size(MAX_UPLOAD_BYTES)
        ));
    }
    Ok(size)
}

/// Split `paths` into accepted and rejected by [`preflight_file`].
pub fn preflight_paths(paths: Vec<PathBuf>) -> (Vec<PathBuf>, Vec<RejectedAttachment>) {
    let mut accepted = Vec::with_capacity(paths.len());
    let mut rejected = Vec::new();
    for path in paths {
        match preflight_file(&path) {
            Ok(_) => accepted.push(path),
            Err(reason) => rejected.push(RejectedAttachment { path, reason }),
        }
    }
    (accepted, rejected)
}

pub use crate::media::{UploadBatchProgress, UploadFileProgress, UploadFileState};

/// A live batch can stay quiet after its last chunk progress event while:
/// - `chat.rs` `FILE_DONE_TIMEOUT` waits up to 90 s for the `file_done` event,
/// - the final `post_form` is bounded by the 35 s HTTP timeout in `session.rs`,
/// - a video thumbnail calls `post_multipart`, bounded by
///   [`crate::session::Session::MULTIPART_UPLOAD_TIMEOUT_SECS`] (90 s).
///
/// Probe/thumbnail shell-outs have no own timeout, so add a 60 s margin:
/// 90 + 35 + 90 + 60 = 275 s before treating an active batch as abandoned.
const UPLOAD_PROGRESS_STALE_AFTER: std::time::Duration = std::time::Duration::from_secs(
    crate::chat::FILE_DONE_TIMEOUT.as_secs()
        + 35
        + crate::session::Session::MULTIPART_UPLOAD_TIMEOUT_SECS
        + 60,
);

/// Monotonic batch id; callbacks from an older detached task carry a stale id
/// and are ignored instead of mutating a newer batch.
static NEXT_UPLOAD_GENERATION: AtomicU64 = AtomicU64::new(1);

fn next_upload_generation() -> u64 {
    NEXT_UPLOAD_GENERATION.fetch_add(1, Ordering::Relaxed)
}

/// One upload batch's generation and shared per-send cancel token.
pub struct UploadBatchHandle {
    pub generation: u64,
    pub cancel: Arc<AtomicBool>,
}

/// The single upload batch tracked for send gating and progress snapshots.
struct UploadRegistry {
    generation: u64,
    files: Vec<UploadFileProgress>,
    cancel: Arc<AtomicBool>,
    active: bool,
    last_progress: std::time::Instant,
}

static UPLOAD_REGISTRY: Mutex<Option<UploadRegistry>> = Mutex::new(None);

fn upload_registry() -> std::sync::MutexGuard<'static, Option<UploadRegistry>> {
    UPLOAD_REGISTRY.lock().unwrap_or_else(|e| e.into_inner())
}

/// Start watching a new upload batch and return its generation plus per-send cancel token.
///
/// The token follows the existing `Arc<AtomicBool>` style: the UI flips it and the
/// upload loop checks it between chunks and between files.
pub fn begin_upload_batch(paths: &[PathBuf]) -> UploadBatchHandle {
    let cancel = Arc::new(AtomicBool::new(false));
    let generation = next_upload_generation();
    let total_files = paths.len();
    let files = paths
        .iter()
        .enumerate()
        .map(|(index, path)| UploadFileProgress {
            path: path.clone(),
            index,
            total_files,
            total_bytes: std::fs::metadata(path).map(|m| m.len()).unwrap_or(0),
            ..Default::default()
        })
        .collect();
    *upload_registry() = Some(UploadRegistry {
        generation,
        files,
        cancel: cancel.clone(),
        active: true,
        last_progress: std::time::Instant::now(),
    });
    UploadBatchHandle { generation, cancel }
}

/// Record one uploaded chunk for the file at `index` when `generation` matches.
pub fn report_upload_chunk(
    generation: u64,
    index: usize,
    progress: crate::chat::UploadChunkProgress,
) {
    let mut guard = upload_registry();
    let Some(reg) = guard.as_mut() else { return };
    if reg.generation != generation {
        return;
    }
    let Some(file) = reg.files.get_mut(index) else { return };
    if file.state.is_terminal() {
        return;
    }
    file.state = UploadFileState::Uploading;
    file.done_chunks = progress.done_chunks;
    file.total_chunks = progress.total_chunks;
    file.done_bytes = progress.done_bytes;
    file.total_bytes = progress.total_bytes;
    reg.last_progress = std::time::Instant::now();
}

/// Mark the file at `index` terminal when `generation` matches.
pub fn finish_upload_file(generation: u64, index: usize, state: UploadFileState) {
    let mut guard = upload_registry();
    let Some(reg) = guard.as_mut() else { return };
    if reg.generation != generation {
        return;
    }
    reg.last_progress = std::time::Instant::now();
    let Some(file) = reg.files.get_mut(index) else { return };
    file.state = state;
    if state == UploadFileState::Sent {
        file.done_chunks = file.total_chunks;
        file.done_bytes = file.total_bytes;
    }
}

/// Close the batch when `generation` matches. With `cancelled` every still-pending
/// file is marked [`UploadFileState::Cancelled`] so the progress snapshot records
/// what did not go out.
pub fn finish_upload_batch(generation: u64, cancelled: bool) {
    let mut guard = upload_registry();
    let Some(reg) = guard.as_mut() else { return };
    if reg.generation != generation {
        return;
    }
    reg.last_progress = std::time::Instant::now();
    reg.active = false;
    if cancelled {
        for file in &mut reg.files {
            if file.state == UploadFileState::Pending {
                file.state = UploadFileState::Cancelled;
            }
        }
    }
}

/// Adopt a progress snapshot received from the daemon-side uploader (remote mode).
pub fn apply_remote_upload_progress(progress: UploadBatchProgress) {
    let mut guard = upload_registry();
    let now = std::time::Instant::now();
    match guard.as_mut() {
        Some(reg) => {
            reg.files = progress.files;
            reg.active = progress.active;
            reg.last_progress = now;
        }
        None => {
            *guard = Some(UploadRegistry {
                generation: next_upload_generation(),
                files: progress.files,
                cancel: Arc::new(AtomicBool::new(false)),
                active: progress.active,
                last_progress: now,
            });
        }
    }
}

/// Snapshot of the tracked upload batch, if any.
pub fn upload_progress() -> Option<UploadBatchProgress> {
    let guard = upload_registry();
    guard.as_ref().map(|reg| UploadBatchProgress {
        files: reg.files.clone(),
        active: reg.active,
    })
}

/// Ask the active batch to stop. Only flips the shared token: the upload loop
/// observes it between chunks and files, never mid-request.
pub fn request_upload_cancel() {
    let guard = upload_registry();
    if let Some(reg) = guard.as_ref() {
        reg.cancel.store(true, Ordering::SeqCst);
    }
}

/// Drop the tracked upload batch (logout / account switch / daemon reset).
pub fn reset_upload_registry() {
    *upload_registry() = None;
    NEXT_UPLOAD_GENERATION.fetch_add(1, Ordering::Relaxed);
}

/// Whether an upload batch is still running; a stale active batch is cleared
/// and its generation retired so the composer's send gate can recover without
/// an explicit cancel action and old callbacks cannot touch the next batch.
pub fn is_upload_active() -> bool {
    let mut guard = upload_registry();
    let stale_active = {
        let Some(reg) = guard.as_ref() else {
            return false;
        };
        if !reg.active {
            return false;
        }
        reg.last_progress.elapsed() > UPLOAD_PROGRESS_STALE_AFTER
    };
    if stale_active {
        *guard = None;
        NEXT_UPLOAD_GENERATION.fetch_add(1, Ordering::Relaxed);
        return false;
    }
    true
}

/// Decode a small preview for image files; other files return `None`.
pub fn prepare_one(path: PathBuf) -> PreparedAttachment {
    let preview = if is_image_path(&path) {
        image::open(&path).ok().map(|img| {
            let rgba = img.to_rgba8();
            let (w, h) = rgba.dimensions();
            let thumb = if w > THUMB_EDGE || h > THUMB_EDGE {
                image::imageops::thumbnail(&rgba, THUMB_EDGE, THUMB_EDGE)
            } else {
                rgba
            };
            let (tw, th) = thumb.dimensions();
            let col = egui::ColorImage::from_rgba_unmultiplied(
                [tw as usize, th as usize],
                thumb.as_raw(),
            );
            (w, h, col)
        })
    } else {
        None
    };
    PreparedAttachment { path, preview }
}

/// Whether a queued tile renders an image preview instead of a file icon:
/// the path classifies as an image and the effective send kind is Photo
/// (an explicit File/Video override keeps the icon on purpose).
pub fn tile_shows_image_preview(path: &Path, kind: SendKind) -> bool {
    is_image_path(path) && effective_send_kind(path, kind) == SendKind::Photo
}

/// Byte cap read before decoding one composer preview. The source file is
/// already bounded by [`MAX_UPLOAD_BYTES`] at preflight, but a preview only
/// needs a sane image, so a much tighter cap is enforced here too.
pub const PREVIEW_FILE_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// Longest source edge accepted by the preview decoder.
const PREVIEW_MAX_DIM: u32 = 10_000;
/// Decoder allocation cap for one preview (mirrors the backup image decode).
const PREVIEW_MAX_ALLOC: u64 = 128 * 1024 * 1024;

/// Identity of a queued file for the thumbnail cache: path plus the metadata
/// that invalidates a stale decode.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct PreviewKey {
    pub path: PathBuf,
    pub mtime: std::time::SystemTime,
    pub size: u64,
}

impl PreviewKey {
    /// Cache key for `path`, or `None` when it is not a readable regular file.
    pub fn of(path: &Path) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        if !meta.is_file() {
            return None;
        }
        Some(Self {
            path: path.to_path_buf(),
            mtime: meta.modified().ok()?,
            size: meta.len(),
        })
    }
}

/// State one queued local preview can be in.
#[derive(Debug)]
pub enum PreviewPoll {
    /// The file is gone or unreadable: keep the icon tile.
    Unavailable,
    /// The bounded decode is running on its own thread.
    Loading,
    /// Decoded; the caller turns it into a texture.
    Ready {
        dims: (u32, u32),
        image: egui::ColorImage,
    },
    /// Decode failed; the icon tile stays until the file changes.
    Failed,
}

enum PreviewSlot {
    Loading,
    Ready(Option<(u32, u32, egui::ColorImage)>),
}

/// Bounded cache of composer thumbnails, keyed by [`PreviewKey`].
static PREVIEW_CACHE: LazyLock<Mutex<HashMap<PreviewKey, PreviewSlot>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Keep the decoded-thumbnail cache small: at most this many entries; when
/// it overflows, settled entries are dropped (live requests stay).
const PREVIEW_CACHE_MAX: usize = 128;

fn preview_cache() -> std::sync::MutexGuard<'static, HashMap<PreviewKey, PreviewSlot>> {
    PREVIEW_CACHE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Ask for (or poll) a bounded thumbnail of a queued local file.
///
/// The first call for a path spawns the decode on a plain thread; later calls
/// report its state. Keyed by `(path, mtime, size)`, so a rewritten file is
/// decoded again. Never blocks on the decode: the egui frame only polls.
pub fn poll_local_preview(path: &Path) -> PreviewPoll {
    let Some(key) = PreviewKey::of(path) else {
        return PreviewPoll::Unavailable;
    };
    {
        let mut cache = preview_cache();
        match cache.get(&key) {
            Some(PreviewSlot::Ready(Some((w, h, img)))) => {
                return PreviewPoll::Ready {
                    dims: (*w, *h),
                    image: img.clone(),
                };
            }
            Some(PreviewSlot::Ready(None)) => return PreviewPoll::Failed,
            Some(PreviewSlot::Loading) => return PreviewPoll::Loading,
            None => {
                if cache.len() >= PREVIEW_CACHE_MAX {
                    cache.retain(|_, slot| matches!(slot, PreviewSlot::Loading));
                }
                cache.insert(key.clone(), PreviewSlot::Loading);
            }
        }
    }
    std::thread::spawn(move || {
        let decoded = decode_local_preview(&key.path);
        let mut cache = preview_cache();
        cache.insert(key, PreviewSlot::Ready(decoded));
    });
    PreviewPoll::Loading
}

/// Decode one bounded thumbnail off the UI thread; `None` on any rejection.
fn decode_local_preview(path: &Path) -> Option<(u32, u32, egui::ColorImage)> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > PREVIEW_FILE_MAX_BYTES {
        return None;
    }
    let mut reader = image::ImageReader::open(path).ok()?.with_guessed_format().ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(PREVIEW_MAX_DIM);
    limits.max_image_height = Some(PREVIEW_MAX_DIM);
    limits.max_alloc = Some(PREVIEW_MAX_ALLOC);
    reader.limits(limits);
    let img = reader.decode().ok()?;
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let thumb = if w > THUMB_EDGE || h > THUMB_EDGE {
        image::imageops::thumbnail(&rgba, THUMB_EDGE, THUMB_EDGE)
    } else {
        rgba
    };
    let (tw, th) = thumb.dimensions();
    let col = egui::ColorImage::from_rgba_unmultiplied(
        [tw as usize, th as usize],
        thumb.as_raw(),
    );
    Some((w, h, col))
}

/// Resolve paths into a capped batch with previews, after the queue-time preflight
/// ([`preflight_paths`]): rejected files never reach the composer queue and travel
/// with the batch so the caller can toast their Vietnamese reasons. Blocking: call
/// from a worker thread.
pub fn prepare_batch(paths: Vec<PathBuf>) -> PreparedBatch {
    let (accepted, rejected) = preflight_paths(paths);
    let truncated = accepted.len().saturating_sub(MAX_PENDING_ATTACHMENTS);
    let items = accepted
        .into_iter()
        .take(MAX_PENDING_ATTACHMENTS)
        .map(prepare_one)
        .collect();
    PreparedBatch {
        items,
        truncated,
        rejected,
    }
}

/// Open the native dialog for `mode`. Returns `None` when the user cancels; a chosen
/// folder with no eligible files yields `Some(vec![])`. Blocking: call from a worker thread.
pub fn pick_attachments(mode: PickMode) -> Option<Vec<PathBuf>> {
    let picked = match mode {
        PickMode::Images => pick_native_files(true, true),
        PickMode::Files => pick_native_files(false, true),
        PickMode::Folder => {
            let dir = pick_native_folder()?;
            return Some(list_folder_files(&dir).unwrap_or_else(|e| {
                crate::logger::log_error("gui::pick_folder", &format!("{}: {e}", dir.display()));
                Vec::new()
            }));
        }
    };
    (!picked.is_empty()).then_some(picked)
}

/// Single-file native dialog for settings flows (history import). Blocking.
pub fn pick_single_file() -> Option<PathBuf> {
    pick_native_files(false, false).into_iter().next()
}

/// Copied files on the clipboard (Explorer / Finder / file managers), in clipboard order.
pub fn read_clipboard_file_list() -> Vec<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        win::clipboard_hdrop_paths()
    }
    #[cfg(target_os = "macos")]
    {
        // Finder puts every copied file on the pasteboard as an NSURL; JXA reads them all.
        let script = "ObjC.import('AppKit');\
            var pb = $.NSPasteboard.generalPasteboard;\
            var urls = pb.readObjectsForClassesOptions($([$.NSURL]), $({}));\
            var out = [];\
            if (urls) { for (var i = 0; i < urls.count; i++) {\
              var u = urls.objectAtIndex(i); if (u.isFileURL) out.push(ObjC.unwrap(u.path)); } }\
            out.join('\\n');";
        std::process::Command::new("osascript")
            .args(["-l", "JavaScript", "-e", script])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| parse_line_paths(&String::from_utf8_lossy(&o.stdout)))
            .unwrap_or_default()
            .into_iter()
            .filter(|p| p.is_file())
            .collect()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        for (prog, args) in [
            ("wl-paste", &["--no-newline", "--type", "text/uri-list"][..]),
            (
                "xclip",
                &["-selection", "clipboard", "-t", "text/uri-list", "-o"][..],
            ),
        ] {
            if let Ok(out) = std::process::Command::new(prog).args(args).output() {
                if out.status.success() {
                    let paths: Vec<PathBuf> = parse_uri_list(&String::from_utf8_lossy(&out.stdout))
                        .into_iter()
                        .filter(|p| p.is_file())
                        .collect();
                    if !paths.is_empty() {
                        return paths;
                    }
                }
            }
        }
        Vec::new()
    }
}

/// Win32 open-file dialog; `multi` enables multi-select. Empty on cancel.
#[cfg(target_os = "windows")]
fn pick_native_files(images_only: bool, multi: bool) -> Vec<PathBuf> {
    win::open_file_dialog(images_only, multi)
}

/// Win32 folder browser; `None` on cancel.
#[cfg(target_os = "windows")]
fn pick_native_folder() -> Option<PathBuf> {
    win::browse_for_folder("Chọn thư mục")
}

/// AppleScript `choose file`, optionally multi-select and image-only. Empty on cancel.
#[cfg(target_os = "macos")]
fn pick_native_files(images_only: bool, multi: bool) -> Vec<PathBuf> {
    let (prompt, of_type) = if images_only {
        (
            "Chọn hình ảnh để gửi qua Zalo",
            " of type {\"public.image\"}",
        )
    } else {
        ("Chọn tập tin đính kèm để gửi qua Zalo", "")
    };
    let multi_clause = if multi {
        " with multiple selections allowed"
    } else {
        ""
    };
    let script = format!(
        "set fs to (choose file with prompt \"{prompt}\"{of_type}{multi_clause})\n\
         if class of fs is not list then set fs to {{fs}}\n\
         set out to \"\"\n\
         repeat with f in fs\n\
         set out to out & POSIX path of f & linefeed\n\
         end repeat\n\
         return out"
    );
    run_dialog_command("osascript", &["-e", &script]).unwrap_or_default()
}

/// AppleScript `choose folder`; `None` on cancel.
#[cfg(target_os = "macos")]
fn pick_native_folder() -> Option<PathBuf> {
    run_dialog_command(
        "osascript",
        &[
            "-e",
            "POSIX path of (choose folder with prompt \"Chọn thư mục để gửi qua Zalo\")",
        ],
    )
    .unwrap_or_default()
    .into_iter()
    .next()
}

/// zenity file dialog, falling back to kdialog when zenity is missing or cannot open.
/// Empty on cancel.
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn pick_native_files(images_only: bool, multi: bool) -> Vec<PathBuf> {
    pick_files_with_helpers(run_dialog_command, images_only, multi)
}

/// zenity → kdialog file-picker dispatch over an injectable helper runner. `run` returns
/// `None` when a helper could not open (try the next one) and `Some(paths)` otherwise,
/// where an empty list is a cancel and must not fall through to kdialog.
#[cfg_attr(any(target_os = "windows", target_os = "macos"), allow(dead_code))]
fn pick_files_with_helpers(
    mut run: impl FnMut(&str, &[&str]) -> Option<Vec<PathBuf>>,
    images_only: bool,
    multi: bool,
) -> Vec<PathBuf> {
    let mut zenity_args = vec!["--file-selection"];
    if multi {
        zenity_args.extend(["--multiple", "--separator=\n"]);
    }
    if images_only {
        zenity_args.push("--file-filter=Images | *.png *.jpg *.jpeg *.webp *.gif *.bmp");
    }
    // Fall back to kdialog only when zenity is missing or cannot open, never after a cancel.
    if let Some(picked) = run("zenity", &zenity_args) {
        return picked;
    }
    let mut kdialog_args = vec!["--getopenfilename"];
    if multi || images_only {
        // kdialog takes the start dir before the filter; "." keeps its default location.
        kdialog_args.push(".");
    }
    if images_only {
        kdialog_args.push("*.png *.jpg *.jpeg *.webp *.gif *.bmp|Images");
    }
    if multi {
        kdialog_args.extend(["--multiple", "--separate-output"]);
    }
    match run("kdialog", &kdialog_args) {
        Some(picked) => picked,
        None => {
            crate::logger::log_error(
                "gui::file_dialog",
                "Không mở được hộp thoại chọn tệp: thiếu zenity và kdialog. Hãy cài đặt một trong hai gói (ví dụ: sudo apt install zenity).",
            );
            Vec::new()
        }
    }
}

/// zenity directory dialog, falling back to kdialog; `None` on cancel.
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn pick_native_folder() -> Option<PathBuf> {
    run_dialog_command("zenity", &["--file-selection", "--directory"])
        .or_else(|| run_dialog_command("kdialog", &["--getexistingdirectory"]))?
        .into_iter()
        .next()
}

/// Run a dialog helper and parse the chosen paths. `None` means the helper is missing or
/// could not open (try another helper); `Some(empty)` means the user cancelled.
#[cfg(not(target_os = "windows"))]
fn run_dialog_command(prog: &str, args: &[&str]) -> Option<Vec<PathBuf>> {
    match std::process::Command::new(prog).args(args).output() {
        Ok(out) if out.status.success() => {
            Some(parse_line_paths(&String::from_utf8_lossy(&out.stdout)))
        }
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            if dialog_failed_to_open(out.status.code(), &stderr) {
                crate::logger::log_error(
                    "gui::file_dialog",
                    &format!("{prog} failed ({:?}): {}", out.status.code(), stderr.trim()),
                );
                None
            } else {
                Some(Vec::new())
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            crate::logger::log_error("gui::file_dialog", &format!("{prog}: {e} (permission denied)"));
            None
        }
        Err(e) => {
            crate::logger::log_error("gui::file_dialog", &format!("{prog}: {e}"));
            None
        }
    }
}

/// Whether a non-zero dialog exit is a failure to open rather than a cancel. zenity and
/// kdialog exit with 1 on cancel; any other code, a signal, or a display error means the
/// dialog never appeared.
#[cfg_attr(windows, allow(dead_code))]
fn dialog_failed_to_open(code: Option<i32>, stderr: &str) -> bool {
    let stderr = stderr.to_ascii_lowercase();
    const DISPLAY_ERRORS: [&str; 3] = [
        "cannot open display",
        "could not connect to display",
        // GTK's gtk_init failure text, printed by zenity before exiting with status 1.
        "failed to open display",
    ];
    code != Some(1) || DISPLAY_ERRORS.iter().any(|e| stderr.contains(e))
}

#[cfg(target_os = "windows")]
pub(super) mod win {
    use std::ffi::c_void;
    use std::path::PathBuf;

    /// Characters reserved for `GetOpenFileNameW` results: 50 long paths fit comfortably.
    const MULTISELECT_BUF_CHARS: usize = 64 * 1024;

    #[repr(C)]
    struct OpenFileNameW {
        l_struct_size: u32,
        hwnd_owner: *mut c_void,
        h_instance: *mut c_void,
        lpstr_filter: *const u16,
        lpstr_custom_filter: *mut u16,
        n_max_cust_filter: u32,
        n_filter_index: u32,
        lpstr_file: *mut u16,
        n_max_file: u32,
        lpstr_file_title: *mut u16,
        n_max_file_title: u32,
        lpstr_initial_dir: *const u16,
        lpstr_title: *const u16,
        flags: u32,
        n_file_offset: u16,
        n_file_extension: u16,
        lpstr_def_ext: *const u16,
        l_cust_data: usize,
        lpfn_hook: *const c_void,
        lp_template_name: *const u16,
        pv_reserved: *mut c_void,
        dw_reserved: u32,
        flags_ex: u32,
    }

    #[repr(C)]
    struct BrowseInfoW {
        hwnd_owner: *mut c_void,
        pidl_root: *const c_void,
        psz_display_name: *mut u16,
        lpsz_title: *const u16,
        ul_flags: u32,
        lpfn: *const c_void,
        l_param: isize,
        i_image: i32,
    }

    #[link(name = "comdlg32")]
    extern "system" {
        fn GetOpenFileNameW(lpofn: *mut OpenFileNameW) -> i32;
        fn CommDlgExtendedError() -> u32;
    }
    #[link(name = "shell32")]
    extern "system" {
        fn SHBrowseForFolderW(lpbi: *mut BrowseInfoW) -> *mut c_void;
        fn SHGetPathFromIDListW(pidl: *const c_void, psz_path: *mut u16) -> i32;
        fn DragQueryFileW(h_drop: *mut c_void, i_file: u32, lpsz_file: *mut u16, cch: u32) -> u32;
    }
    #[link(name = "ole32")]
    extern "system" {
        fn CoInitializeEx(pv_reserved: *mut c_void, dw_co_init: u32) -> i32;
        fn CoUninitialize();
        fn CoTaskMemFree(pv: *mut c_void);
    }
    #[link(name = "user32")]
    extern "system" {
        fn IsClipboardFormatAvailable(format: u32) -> i32;
        fn OpenClipboard(h_wnd_new_owner: *mut c_void) -> i32;
        fn CloseClipboard() -> i32;
        fn GetClipboardData(u_format: u32) -> *mut c_void;
    }

    /// NUL-terminated UTF-16 for Win32 wide-string parameters.
    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Show `GetOpenFileNameW` and return the chosen paths; logs dialog errors, empty on cancel.
    pub(super) fn open_file_dialog(images_only: bool, multi: bool) -> Vec<PathBuf> {
        let filter_raw = if images_only {
            "Image Files (*.png;*.jpg;*.jpeg;*.webp;*.gif;*.bmp)\0*.png;*.jpg;*.jpeg;*.webp;*.gif;*.bmp\0All Files (*.*)\0*.*\0"
        } else {
            "All Files (*.*)\0*.*\0Video & Media (*.mp4;*.mov;*.mkv;*.mp3;*.wav)\0*.mp4;*.mov;*.mkv;*.mp3;*.wav\0Documents (*.pdf;*.zip;*.docx;*.xlsx;*.txt)\0*.pdf;*.zip;*.docx;*.xlsx;*.txt\0"
        };
        let title = match (images_only, multi) {
            (true, _) => "Chọn hình ảnh để gửi qua Zalo (có thể chọn nhiều)",
            (false, true) => "Chọn tập tin đính kèm để gửi qua Zalo (có thể chọn nhiều)",
            (false, false) => "Chọn tập tin",
        };
        // `wide` appends the final NUL, giving the double-NUL the filter list requires.
        let filter_u16 = wide(filter_raw);
        let title_u16 = wide(title);
        let mut file_buf = vec![0u16; MULTISELECT_BUF_CHARS];
        const OFN_NOCHANGEDIR: u32 = 0x0000_0008;
        const OFN_ALLOWMULTISELECT: u32 = 0x0000_0200;
        const OFN_PATHMUSTEXIST: u32 = 0x0000_0800;
        const OFN_FILEMUSTEXIST: u32 = 0x0000_1000;
        const OFN_EXPLORER: u32 = 0x0008_0000;
        let mut ofn = OpenFileNameW {
            l_struct_size: std::mem::size_of::<OpenFileNameW>() as u32,
            hwnd_owner: std::ptr::null_mut(),
            h_instance: std::ptr::null_mut(),
            lpstr_filter: filter_u16.as_ptr(),
            lpstr_custom_filter: std::ptr::null_mut(),
            n_max_cust_filter: 0,
            n_filter_index: 1,
            lpstr_file: file_buf.as_mut_ptr(),
            n_max_file: file_buf.len() as u32,
            lpstr_file_title: std::ptr::null_mut(),
            n_max_file_title: 0,
            lpstr_initial_dir: std::ptr::null(),
            lpstr_title: title_u16.as_ptr(),
            flags: OFN_EXPLORER
                | (if multi { OFN_ALLOWMULTISELECT } else { 0 })
                | OFN_FILEMUSTEXIST
                | OFN_PATHMUSTEXIST
                | OFN_NOCHANGEDIR,
            n_file_offset: 0,
            n_file_extension: 0,
            lpstr_def_ext: std::ptr::null(),
            l_cust_data: 0,
            lpfn_hook: std::ptr::null(),
            lp_template_name: std::ptr::null(),
            pv_reserved: std::ptr::null_mut(),
            dw_reserved: 0,
            flags_ex: 0,
        };
        // SAFETY: every pointer in `ofn` references a buffer that outlives this call.
        let ok = unsafe { GetOpenFileNameW(&mut ofn) };
        if ok == 0 {
            // SAFETY: plain query of the thread-local common dialog error code.
            let code = unsafe { CommDlgExtendedError() };
            if code != 0 {
                crate::logger::log_error(
                    "gui::file_dialog",
                    &format!("GetOpenFileNameW failed: 0x{code:04X}"),
                );
            }
            return Vec::new();
        }
        super::parse_multiselect_buffer(&file_buf)
    }

    /// Show `SHBrowseForFolderW` with COM initialised for this thread; `None` on cancel.
    pub(in crate::gui) fn browse_for_folder(title: &str) -> Option<PathBuf> {
        const COINIT_APARTMENTTHREADED: u32 = 0x2;
        const BIF_RETURNONLYFSDIRS: u32 = 0x0001;
        const BIF_NEWDIALOGSTYLE: u32 = 0x0040;
        const MAX_PATH_CHARS: usize = 260;

        // SAFETY: COM is initialised on this blocking worker thread and balanced below;
        // the PIDL is freed with CoTaskMemFree as SHBrowseForFolderW requires.
        unsafe {
            let hr = CoInitializeEx(std::ptr::null_mut(), COINIT_APARTMENTTHREADED);
            let com_ready = hr >= 0;
            let title = wide(title);
            let mut display = vec![0u16; MAX_PATH_CHARS];
            let mut bi = BrowseInfoW {
                hwnd_owner: std::ptr::null_mut(),
                pidl_root: std::ptr::null(),
                psz_display_name: display.as_mut_ptr(),
                lpsz_title: title.as_ptr(),
                ul_flags: BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE,
                lpfn: std::ptr::null(),
                l_param: 0,
                i_image: 0,
            };
            let pidl = SHBrowseForFolderW(&mut bi);
            let mut result = None;
            if !pidl.is_null() {
                let mut path_buf = vec![0u16; MAX_PATH_CHARS];
                if SHGetPathFromIDListW(pidl, path_buf.as_mut_ptr()) != 0 {
                    let end = path_buf
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(path_buf.len());
                    if end > 0 {
                        result = Some(PathBuf::from(String::from_utf16_lossy(&path_buf[..end])));
                    }
                }
                CoTaskMemFree(pidl);
            }
            if com_ready {
                CoUninitialize();
            }
            result
        }
    }

    /// Open the Windows clipboard without sleeping on the UI thread.
    pub(in crate::gui) unsafe fn try_open_clipboard() -> bool {
        for _ in 0..32 {
            if OpenClipboard(std::ptr::null_mut()) != 0 {
                return true;
            }
            std::thread::yield_now();
        }
        false
    }

    /// Every path in the clipboard's `CF_HDROP` list, in order; empty when absent or locked.
    pub(super) fn clipboard_hdrop_paths() -> Vec<PathBuf> {
        const CF_HDROP: u32 = 15;
        const QUERY_COUNT: u32 = 0xFFFF_FFFF;
        // SAFETY: the clipboard is opened and closed on this thread; DragQueryFileW copies
        // each name into an owned buffer before the handle is released.
        unsafe {
            if IsClipboardFormatAvailable(CF_HDROP) == 0 {
                return Vec::new();
            }
            if !try_open_clipboard() {
                return Vec::new();
            }
            let mut paths = Vec::new();
            let hdrop = GetClipboardData(CF_HDROP);
            if !hdrop.is_null() {
                let count = DragQueryFileW(hdrop, QUERY_COUNT, std::ptr::null_mut(), 0);
                for idx in 0..count {
                    let needed = DragQueryFileW(hdrop, idx, std::ptr::null_mut(), 0) as usize;
                    if needed == 0 {
                        continue;
                    }
                    let mut buf = vec![0u16; needed + 1];
                    let got =
                        DragQueryFileW(hdrop, idx, buf.as_mut_ptr(), buf.len() as u32) as usize;
                    if got > 0 && got <= needed {
                        paths.push(PathBuf::from(String::from_utf16_lossy(&buf[..got])));
                    }
                }
            }
            CloseClipboard();
            paths
        }
    }
}

#[cfg(test)]
mod send_kind_tests {
    use super::*;

    fn item(path: &str, kind: SendKind) -> SendAttachmentItem {
        SendAttachmentItem {
            id: next_attachment_item_id(),
            path: PathBuf::from(path),
            kind,
        }
    }

    #[test]
    fn effective_kind_follows_extension_until_overridden() {
        assert_eq!(
            effective_send_kind(Path::new("a.png"), SendKind::Auto),
            SendKind::Photo
        );
        assert_eq!(
            effective_send_kind(Path::new("a.mp4"), SendKind::Auto),
            SendKind::Video
        );
        assert_eq!(
            effective_send_kind(Path::new("a.pdf"), SendKind::Auto),
            SendKind::File
        );
        assert_eq!(
            effective_send_kind(Path::new("a.png"), SendKind::File),
            SendKind::File
        );
        assert_eq!(
            effective_send_kind(Path::new("a.pdf"), SendKind::Photo),
            SendKind::Photo
        );
    }

    #[test]
    fn auto_kind_keeps_the_historical_album_planning() {
        let paths = vec![
            PathBuf::from("a.pdf"),
            PathBuf::from("b.png"),
            PathBuf::from("c.mp4"),
            PathBuf::from("d.jpg"),
        ];
        let auto: Vec<SendAttachmentItem> = paths
            .iter()
            .map(|p| item(p.to_str().unwrap(), SendKind::Auto))
            .collect();
        let ordered: Vec<PathBuf> = album_send_order_for(auto.clone())
            .into_iter()
            .map(|it| it.path)
            .collect();
        assert_eq!(ordered, album_send_order(paths.clone()));
        assert_eq!(plan_album_slots_for(&auto), plan_album_slots(&paths));
    }

    #[test]
    fn file_override_leaves_the_album() {
        let items = vec![
            item("a.png", SendKind::Auto),
            item("b.png", SendKind::File),
            item("c.png", SendKind::Auto),
        ];
        let slots = plan_album_slots_for(&items);
        assert_eq!(slots[0], Some((0, 2)));
        assert_eq!(slots[1], None);
        assert_eq!(slots[2], Some((1, 2)));
    }

    #[test]
    fn pending_kind_table_sticks_per_path_and_resets() {
        let path = PathBuf::from("/tmp/ctdozlite_sendkind_table_test.png");
        assert_eq!(pending_send_kind(&path), SendKind::Auto);
        set_pending_send_kind(&path, SendKind::Video);
        assert_eq!(pending_send_kind(&path), SendKind::Video);
        set_pending_send_kind(&path, SendKind::Auto);
        assert_eq!(pending_send_kind(&path), SendKind::Auto);
        set_pending_send_kind(&path, SendKind::File);
        forget_pending_send_kind(&path);
        assert_eq!(pending_send_kind(&path), SendKind::Auto);
    }

    #[test]
    fn non_hd_recompress_shrinks_and_caps_a_large_photo() {
        let src = std::env::temp_dir().join(format!(
            "ctdozlite_sendkind_src_{}.png",
            std::process::id()
        ));
        let mut img = image::RgbImage::new(2000, 1000);
        let mut state: u32 = 0x1234_5678;
        for px in img.pixels_mut() {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            *px = image::Rgb([state as u8, (state >> 8) as u8, (state >> 16) as u8]);
        }
        image::DynamicImage::ImageRgb8(img).save(&src).unwrap();
        let dir = std::env::temp_dir().join(format!(
            "ctdozlite_nonhd_test_{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let result = recompress_non_hd_in(&src, 7, &dir);
        let _ = std::fs::remove_file(&src);
        let (out, before, after) = result.expect("noisy png should recompress smaller");
        let dims = image::image_dimensions(&out).unwrap();
        assert_eq!(out.parent(), Some(dir.as_path()));
        let _ = std::fs::remove_file(&out);
        let _ = std::fs::remove_dir(&dir);
        assert_eq!(dims, (1920, 960));
        assert!(after < before);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// Fresh fixture directory under the test temp area.
    fn non_hd_fixture_dir() -> PathBuf {
        let suffix = non_hd_random_hex().expect("CSPRNG hex");
        let dir = std::env::temp_dir().join(format!("ctdozlite_nonhd_fixture_{suffix}"));
        std::fs::create_dir_all(&dir).expect("create fixture dir");
        dir
    }

    #[test]
    fn non_hd_temp_path_inside_cache_dir_with_random_component() {
        let cache_dir = Path::new("/app-cache/media-cache-entry");
        let random_hex = "0123456789abcdef0123456789abcdef";
        let path = non_hd_temp_path(cache_dir, "photo", 7, random_hex);
        assert_eq!(path.parent(), Some(cache_dir));
        assert_eq!(
            path.file_name().and_then(|n| n.to_str()),
            Some("photo_nonhd_7_0123456789abcdef0123456789abcdef.jpg")
        );
        assert!(!path.starts_with(std::env::temp_dir()));
        let other = non_hd_temp_path(
            cache_dir,
            "photo",
            7,
            "fedcba9876543210fedcba9876543210",
        );
        assert_ne!(path, other);
        let first = non_hd_random_hex().expect("CSPRNG hex");
        let second = non_hd_random_hex().expect("CSPRNG hex");
        for value in [&first, &second] {
            assert_eq!(value.len(), 32);
            assert!(value
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        }
        assert_ne!(first, second);
    }

    #[test]
    fn write_non_hd_temp_creates_private_committed_file() {
        let dir = non_hd_fixture_dir();
        let written =
            write_non_hd_temp(&dir, "photo", 7, b"jpeg-bytes").expect("write private temp");
        assert_eq!(written.parent(), Some(dir.as_path()));
        assert_eq!(written.extension().and_then(|e| e.to_str()), Some("jpg"));
        assert_eq!(
            std::fs::read(&written).expect("read temp photo"),
            b"jpeg-bytes".to_vec()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&written)
                .expect("temp photo metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let second =
            write_non_hd_temp(&dir, "photo", 7, b"jpeg-bytes").expect("write second temp");
        assert_ne!(written, second);
        let _ = std::fs::remove_file(&written);
        let _ = std::fs::remove_file(&second);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn non_hd_recompress_rejects_oversized_source_header() {
        let dir = non_hd_fixture_dir();
        let src = dir.join("wide.png");
        image::DynamicImage::ImageRgb8(image::RgbImage::new(8001, 1))
            .save(&src)
            .unwrap();
        assert!(recompress_non_hd_in(&src, 7, &dir).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shared_family_classifies_send_paths() {
        assert!(is_image_path(Path::new("a.heic")));
        assert!(is_image_path(Path::new("a.JXL")));
        assert!(is_image_path(Path::new("a.tiff")));
        assert!(!is_image_path(Path::new("a.pdf")));
        assert!(is_video_path(Path::new("a.m4v")));
        assert!(!is_video_path(Path::new("a.gif")));
    }

    #[test]
    fn only_image_tiles_sent_as_photo_show_a_preview() {
        let png = Path::new("a.png");
        assert!(tile_shows_image_preview(png, SendKind::Auto));
        assert!(tile_shows_image_preview(png, SendKind::Photo));
        assert!(!tile_shows_image_preview(png, SendKind::File));
        assert!(!tile_shows_image_preview(png, SendKind::Video));
        assert!(!tile_shows_image_preview(Path::new("a.pdf"), SendKind::Auto));
        assert!(!tile_shows_image_preview(
            Path::new("a.mp4"),
            SendKind::Auto
        ));
    }

    #[test]
    fn preview_key_follows_path_metadata_and_rejects_missing_files() {
        let path = temp_file("preview_key.bin", 4);
        let first = PreviewKey::of(&path).expect("readable file keys");
        assert_eq!(first.path, path);
        assert_eq!(first.size, 4);
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("open temp file");
        file.write_all(&[1u8; 3]).expect("grow temp file");
        drop(file);
        let second = PreviewKey::of(&path).expect("readable file keys again");
        assert_eq!(second.size, 7);
        assert_ne!(first, second, "size change invalidates the cached decode");
        let _ = std::fs::remove_file(&path);
        assert!(PreviewKey::of(&path).is_none());
    }

    fn temp_file(name: &str, bytes: usize) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "ctdozlite_preflight_{}_{name}",
            std::process::id()
        ));
        let mut file = std::fs::File::create(&path).expect("create temp file");
        file.write_all(&vec![7u8; bytes]).expect("write temp file");
        path
    }

    #[test]
    fn preflight_accepts_non_empty_regular_file() {
        let path = temp_file("ok.bin", 8);
        assert_eq!(preflight_file(&path), Ok(8));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn preflight_rejects_empty_and_missing_files_in_vietnamese() {
        let empty = temp_file("empty.bin", 0);
        let reason = preflight_file(&empty).expect_err("empty file rejected");
        assert!(reason.contains("rỗng"), "{reason}");
        let _ = std::fs::remove_file(empty);
        let missing = std::env::temp_dir().join("ctdozlite_preflight_missing_never_exists");
        let reason = preflight_file(&missing).expect_err("missing file rejected");
        assert!(reason.contains("không đọc được"), "{reason}");
    }

    #[test]
    fn preflight_rejects_directory_as_unsupported_type() {
        let dir = std::env::temp_dir().join(format!(
            "ctdozlite_preflight_dir_{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let reason = preflight_file(&dir).expect_err("directory rejected");
        assert!(reason.contains("không hỗ trợ"), "{reason}");
        let _ = std::fs::remove_dir(dir);
    }

    #[test]
    fn preflight_split_keeps_accepted_and_explains_rejected() {
        let ok = temp_file("split_ok.bin", 4);
        let empty = temp_file("split_empty.bin", 0);
        let (accepted, rejected) = preflight_paths(vec![ok.clone(), empty.clone()]);
        assert_eq!(accepted, vec![ok.clone()]);
        assert_eq!(rejected.len(), 1);
        assert_eq!(rejected[0].path, empty.clone());
        assert!(rejected[0].toast_vi().contains("Bỏ qua"));
        let _ = std::fs::remove_file(ok);
        let _ = std::fs::remove_file(empty);
    }

    static UPLOAD_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn progress(done_chunks: u64, total_chunks: u64) -> crate::chat::UploadChunkProgress {
        crate::chat::UploadChunkProgress {
            done_chunks,
            total_chunks,
            done_bytes: done_chunks * 5,
            total_bytes: total_chunks * 5,
        }
    }

    #[test]
    fn upload_registry_tracks_batch_progress_and_cancel() {
        let _guard = UPLOAD_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let first = temp_file("reg_first.bin", 10);
        let second = temp_file("reg_second.bin", 20);
        let batch = begin_upload_batch(&[first.clone(), second.clone()]);
        let generation = batch.generation;
        let cancel = batch.cancel;
        assert!(!cancel.load(Ordering::SeqCst));
        assert!(is_upload_active());
        report_upload_chunk(generation, 0, progress(1, 2));
        let snapshot = upload_progress().expect("active batch");
        assert_eq!(snapshot.files[0].done_chunks, 1);
        assert_eq!(snapshot.files[0].state, UploadFileState::Uploading);
        assert!((snapshot.files[0].fraction() - 0.5).abs() < f32::EPSILON);
        request_upload_cancel();
        assert!(cancel.load(Ordering::SeqCst));
        finish_upload_file(generation, 0, UploadFileState::Cancelled);
        finish_upload_batch(generation, true);
        let snapshot = upload_progress().expect("finished batch kept until next begin");
        assert!(!snapshot.active);
        assert_eq!(snapshot.files[0].state, UploadFileState::Cancelled);
        assert_eq!(snapshot.files[1].state, UploadFileState::Cancelled);
        reset_upload_registry();
        let _ = std::fs::remove_file(first);
        let _ = std::fs::remove_file(second);
    }

    #[test]
    fn upload_gate_clears_stale_active_batch() {
        let _guard = UPLOAD_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let path = temp_file("reg_stale.bin", 10);
        let batch = begin_upload_batch(std::slice::from_ref(&path));
        let old_generation = batch.generation;
        assert!(is_upload_active());
        {
            let mut guard = upload_registry();
            let reg = guard.as_mut().expect("active batch");
            reg.last_progress = std::time::Instant::now()
                .checked_sub(UPLOAD_PROGRESS_STALE_AFTER + std::time::Duration::from_secs(1))
                .expect("stale instant in the past");
        }
        assert!(!is_upload_active());
        assert!(upload_progress().is_none(), "stale active batch cleared");

        let next_path = temp_file("reg_stale_next.bin", 10);
        let next_batch = begin_upload_batch(std::slice::from_ref(&next_path));
        assert_ne!(old_generation, next_batch.generation);
        report_upload_chunk(old_generation, 0, progress(1, 2));
        finish_upload_file(old_generation, 0, UploadFileState::Sent);
        finish_upload_batch(old_generation, false);
        let snapshot = upload_progress().expect("new batch remains tracked");
        assert!(snapshot.active);
        assert_eq!(snapshot.files[0].state, UploadFileState::Pending);
        assert_eq!(snapshot.files[0].done_chunks, 0);
        reset_upload_registry();
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(next_path);
    }

    #[test]
    fn upload_callbacks_require_current_generation() {
        let _guard = UPLOAD_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let first = temp_file("reg_old_gen.bin", 10);
        let second = temp_file("reg_new_gen.bin", 10);
        let old_batch = begin_upload_batch(std::slice::from_ref(&first));
        let new_batch = begin_upload_batch(std::slice::from_ref(&second));
        assert_ne!(old_batch.generation, new_batch.generation);
        report_upload_chunk(old_batch.generation, 0, progress(1, 2));
        finish_upload_file(old_batch.generation, 0, UploadFileState::Failed);
        finish_upload_batch(old_batch.generation, false);
        let snapshot = upload_progress().expect("new batch still active");
        assert!(snapshot.active);
        assert_eq!(snapshot.files[0].state, UploadFileState::Pending);
        assert_eq!(snapshot.files[0].done_chunks, 0);

        report_upload_chunk(new_batch.generation, 0, progress(1, 2));
        let snapshot = upload_progress().expect("fresh generation applies");
        assert_eq!(snapshot.files[0].state, UploadFileState::Uploading);
        assert_eq!(snapshot.files[0].done_chunks, 1);
        finish_upload_file(new_batch.generation, 0, UploadFileState::Sent);
        let snapshot = upload_progress().expect("fresh finish applies");
        assert_eq!(snapshot.files[0].state, UploadFileState::Sent);
        assert_eq!(snapshot.files[0].done_chunks, 2);
        reset_upload_registry();
        let _ = std::fs::remove_file(first);
        let _ = std::fs::remove_file(second);
    }
}
