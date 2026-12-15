//! Verification of encrypted Zalo Desktop V2 backup headers.
//!
//! The cipher parameters match the installed Zalo Desktop 26.10.20 backup code.
//!
//! # Existing import pipeline (mapped before writing export)
//!
//! GUI entry points are `WorkerCmd::PickDesktopBackup` /
//! `RecoverDesktopBackupKey` / `ImportDesktopBackup` in `src/gui/worker.rs`,
//! driven by `BackupOperation` cancellation in `src/gui.rs`. They consume an
//! encrypted Desktop V2 TAR (`verify_v2_header` / `EncryptedTarReader` here):
//! a `<account_id>/…​.zdb` thread list (JSONL `userId`/`isGroup`), exactly one
//! `<account_id>/*_zmessage.zdb` message file (JSONL records parsed by
//! `parse_desktop_record`), and media cache files named
//! `{cliMsgId}_{fromUid}_{threadId}…`. Import merges those artifacts
//! transactionally into the SQLite store surface owned by `src/store.rs`
//! (`threads`, `messages`, `backup_media`, `backup_unknown_records`,
//! `profile_owner`). Own-format export below is the reverse of that merge: it
//! snapshots exactly that store surface off-thread and lists its media blobs
//! in a hash manifest, so restore writes back through the same tables.
//!
//! # ctdozlite own backup format (not the official format)
//!
//! Files written by own export carry the extension `.ctdozlite-backup` and
//! start with the magic bytes `CTZB` followed by a version byte (`1`). The
//! payload is a ZIP archive (`store.sqlite`, `media/…`, `manifest.json`)
//! encrypted chunk-wise with AES-256-GCM under a PBKDF2-HMAC-SHA256 key
//! derived from the user password (fresh random salt and nonce prefix per
//! file). This is deliberately **not** the official `.zl.zip` encryption or
//! layout: official Zalo cannot open these files, and this code never writes
//! official-format backups.
//!
//! Container layout v1 (integers little-endian except the chunk nonce
//! counter, which is big-endian): a 33-byte header
//! `CTZB | version u8 | kdf_iterations u32 | salt[16] | nonce_prefix[8]`,
//! then chunks of `ct_len u32 | AES-256-GCM ciphertext`. Plaintext chunks are
//! at most 1 MiB; chunk `i` uses nonce `nonce_prefix || i.to_be_bytes()` and
//! AAD `header || i.to_le_bytes() || is_final`, so truncation and tampering
//! fail authentication exactly like a wrong password. The plaintext is a ZIP
//! holding `store.sqlite` (a `VACUUM INTO` snapshot of the account store,
//! with `backup_media` blobs moved out to `media/…` entries), the media files
//! themselves, and `manifest.json`, which lists every entry's relative path,
//! size and SHA-256.

use aes::Aes256;
use anyhow::{bail, Result};
use cipher::{
    block_padding::{NoPadding, Pkcs7},
    BlockDecryptMut, KeyIvInit,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, Ordering};

const MAX_ARCHIVE_ENTRIES: usize = 100_000;
const MAX_ARCHIVE_BYTES: u64 = 20 * 1024 * 1024 * 1024;
const MAX_MEDIA_BYTES: u64 = 512 * 1024 * 1024;
/// Maximum encoded size of a locally decoded photo preview.
pub(crate) const MAX_BACKUP_PREVIEW_BYTES: u64 = 64 * 1024 * 1024;

/// Verify a V2 backup's first encrypted TAR header using an account-specific UIN.
///
/// This is only a preliminary format check: CBC does not authenticate the archive.
/// The caller must validate the remaining stream and every archive entry.
///
/// # Errors
/// Returns an error for a malformed UIN, truncated input, or an invalid header.
pub fn verify_v2_header(ciphertext: &[u8], uin: &str) -> Result<()> {
    if uin.len() != 32 || !uin.is_ascii() {
        bail!("Giá trị tài khoản không hợp lệ");
    }
    if ciphertext.len() < 512 {
        bail!("Tệp sao lưu quá ngắn hoặc bị hỏng");
    }
    let key = Sha256::digest(uin.as_bytes());
    let mut iv = [0u8; 16];
    iv[..3].copy_from_slice(b"zie");
    iv[3..].copy_from_slice(&uin.as_bytes()[..13]);
    let mut header = [0u8; 512];
    header.copy_from_slice(&ciphertext[..512]);
    cbc::Decryptor::<Aes256>::new_from_slices(&key, &iv)
        .map_err(|_| anyhow::anyhow!("Không thể khởi tạo giải mã"))?
        .decrypt_padded_mut::<NoPadding>(&mut header)
        .map_err(|_| anyhow::anyhow!("Không thể đọc bản sao lưu"))?;

    if &header[257..262] != b"ustar" {
        bail!("Giá trị tài khoản không đúng hoặc bản sao lưu không được hỗ trợ");
    }
    let checksum = std::str::from_utf8(&header[148..156])?.trim_matches(|c| c == '\0' || c == ' ');
    let expected = u64::from_str_radix(checksum, 8)
        .map_err(|_| anyhow::anyhow!("Phần đầu bản sao lưu bị hỏng"))?;
    let actual: u64 = header
        .iter()
        .enumerate()
        .map(|(i, &b)| {
            if (148..156).contains(&i) {
                u64::from(b' ')
            } else {
                u64::from(b)
            }
        })
        .sum();
    if expected != actual {
        bail!("Phần đầu bản sao lưu bị hỏng");
    }
    Ok(())
}

/// Decrypt a V2 backup in bounded chunks to a caller-owned staging destination.
///
/// Output may be incomplete if an error occurs. The caller must discard it on failure
/// and validate the entire TAR before importing any contents. CBC is not authenticated.
///
/// # Errors
/// Returns an error for an invalid header, truncated input, bad padding, or I/O failure.
pub fn decrypt_v2<R: Read, W: Write>(mut input: R, mut output: W, uin: &str) -> Result<()> {
    let mut first = [0u8; 512];
    input
        .read_exact(&mut first)
        .map_err(|_| anyhow::anyhow!("Tệp sao lưu quá ngắn hoặc bị hỏng"))?;
    verify_v2_header(&first, uin)?;

    let key = Sha256::digest(uin.as_bytes());
    let mut iv = [0u8; 16];
    iv[..3].copy_from_slice(b"zie");
    iv[3..].copy_from_slice(&uin.as_bytes()[..13]);
    let mut decipher = cbc::Decryptor::<Aes256>::new_from_slices(&key, &iv)
        .map_err(|_| anyhow::anyhow!("Không thể khởi tạo giải mã"))?;
    let mut source = std::io::Cursor::new(first).chain(input);
    let mut buffer = vec![0u8; 64 * 1024 + 32];
    let mut pending = 0;
    loop {
        let n = source.read(&mut buffer[pending..])?;
        pending += n;
        if n == 0 {
            if pending != 16 {
                bail!("Tệp sao lưu bị cắt ngắn hoặc bị hỏng");
            }
            let last = decipher
                .decrypt_padded_mut::<Pkcs7>(&mut buffer[..pending])
                .map_err(|_| anyhow::anyhow!("Tệp sao lưu bị hỏng"))?;
            output.write_all(last)?;
            return Ok(());
        }
        let bytes = (pending.saturating_sub(16) / 16) * 16;
        if bytes > 0 {
            for block in buffer[..bytes].chunks_exact_mut(16) {
                decipher.decrypt_block_mut(cipher::Block::<Aes256>::from_mut_slice(block));
            }
            output.write_all(&buffer[..bytes])?;
            buffer.copy_within(bytes..pending, 0);
            pending -= bytes;
        }
    }
}

/// Check archive entries before extraction; this function does not write files.
///
/// # Errors
/// Returns an error for invalid or unsafe entries, duplicate destinations, resource
/// limits, or incomplete file bodies. Successful validation is not authentication.
pub fn validate_tar<R: Read>(input: R) -> Result<()> {
    const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024 * 1024;
    let mut archive = tar::Archive::new(input);
    let mut destinations = HashSet::new();
    let mut regular_files = HashSet::new();
    let mut ancestor_paths = HashSet::new();
    let mut total = 0u64;
    let mut count = 0usize;
    // Raw entries prevent the TAR parser from buffering unbounded PAX or GNU metadata.
    for item in archive.entries()?.raw(true) {
        let mut entry = item?;
        count += 1;
        if count > MAX_ARCHIVE_ENTRIES {
            bail!("Bản sao lưu có quá nhiều tệp");
        }
        let kind = entry.header().entry_type();
        if !kind.is_file() && !kind.is_dir() {
            bail!("Bản sao lưu chứa mục không được hỗ trợ");
        }
        let bytes = entry.path_bytes();
        let name = std::str::from_utf8(&bytes)
            .map_err(|_| anyhow::anyhow!("Đường dẫn trong bản sao lưu không hợp lệ"))?;
        let name = if kind.is_dir() {
            name.trim_end_matches('/')
        } else {
            name
        };
        if name.is_empty() || name.starts_with('/') || name.contains(['\\', ':']) {
            bail!("Đường dẫn trong bản sao lưu không an toàn");
        }
        let mut parts = Vec::new();
        for part in name.split('/') {
            let upper = part.split('.').next().unwrap_or("").to_ascii_uppercase();
            let reserved = matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
                || (upper.len() == 4
                    && (upper.starts_with("COM") || upper.starts_with("LPT"))
                    && matches!(upper.as_bytes()[3], b'1'..=b'9'));
            if part.is_empty()
                || part == "."
                || part == ".."
                || part.ends_with(['.', ' '])
                || part.contains(['<', '>', '"', '|', '?', '*'])
                || part.chars().any(char::is_control)
                || reserved
            {
                bail!("Đường dẫn trong bản sao lưu không an toàn");
            }
            parts.push(part.to_lowercase());
        }
        let dest = parts.join("/");
        for i in 1..parts.len() {
            let ancestor = parts[..i].join("/");
            if regular_files.contains(&ancestor) {
                bail!("Đường dẫn trong bản sao lưu bị xung đột");
            }
            ancestor_paths.insert(ancestor);
        }
        if !destinations.insert(dest.clone()) {
            bail!("Bản sao lưu có đường dẫn trùng lặp");
        }
        if kind.is_file() {
            if ancestor_paths.contains(&dest) {
                bail!("Đường dẫn trong bản sao lưu bị xung đột");
            }
            regular_files.insert(dest);
        }
        let size = entry.size();
        total = total
            .checked_add(size)
            .ok_or_else(|| anyhow::anyhow!("Bản sao lưu quá lớn"))?;
        if size > MAX_FILE_BYTES || total > MAX_ARCHIVE_BYTES {
            bail!("Bản sao lưu quá lớn");
        }
        if std::io::copy(&mut entry, &mut std::io::sink())? != size {
            bail!("Tệp sao lưu bị cắt ngắn");
        }
    }
    if count == 0 {
        bail!("Bản sao lưu không có dữ liệu");
    }
    // The TAR iterator accepts bare EOF; require the second end marker and
    // consume the rest so a truncated or appended archive cannot pass silently.
    let mut input = archive.into_inner();
    let mut end = [0u8; 512];
    input
        .read_exact(&mut end)
        .map_err(|_| anyhow::anyhow!("Tệp sao lưu bị cắt ngắn"))?;
    if end.iter().any(|b| *b != 0) {
        bail!("Phần cuối bản sao lưu không hợp lệ");
    }
    let mut trailing = 0u64;
    let mut buffer = [0u8; 8192];
    loop {
        let n = input.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        if buffer[..n].iter().any(|b| *b != 0) {
            bail!("Phần cuối bản sao lưu không hợp lệ");
        }
        trailing += n as u64;
    }
    if trailing % 512 != 0 {
        bail!("Phần cuối bản sao lưu không hợp lệ");
    }
    Ok(())
}

/// Convert a verified Desktop backup message to the existing local store shape.
///
/// # Errors
/// Returns an error for missing identity or timestamps, or for message types whose
/// Desktop semantics have not yet been established. The caller must match the
/// conversation against the backup's conversation database before importing it.
pub fn parse_desktop_record(
    record: &serde_json::Value,
    account_id: &str,
) -> Result<crate::store::StoredMessage> {
    use serde_json::{json, Value};
    if account_id.is_empty() {
        bail!("Thiếu mã tài khoản hiện tại");
    }
    let mut normalized = record.clone();
    let object = normalized
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("Tin nhắn không hợp lệ"))?;
    let read_id = |key: &str| -> Option<String> {
        match record.get(key)? {
            Value::String(v) if !v.is_empty() => Some(v.clone()),
            Value::Number(v) => Some(v.to_string()),
            _ => None,
        }
    };
    let id = read_id("msgId").ok_or_else(|| anyhow::anyhow!("Tin nhắn thiếu mã"))?;
    let thread_id = read_id("toUid").ok_or_else(|| anyhow::anyhow!("Tin nhắn thiếu hội thoại"))?;
    let sender_id = read_id("fromUid").unwrap_or_default();
    let wire: serde_json::Map<String, Value> = [
        "msgId",
        "cliMsgId",
        "fromUid",
        "toUid",
        "msgType",
        "serverTime",
    ]
    .into_iter()
    .filter_map(|key| record.get(key).map(|value| (key.to_owned(), value.clone())))
    .collect();
    let timestamp = record
        .get("serverTime")
        .and_then(|v| match v {
            Value::Number(n) => n.as_i64(),
            Value::String(s) => s.parse().ok(),
            _ => None,
        })
        .filter(|v| *v > 0)
        .unwrap_or(0);
    let kind = match (
        record
            .get("msgType")
            .and_then(Value::as_i64)
            .filter(|_| !sender_id.is_empty() && timestamp > 0),
        record.get("message"),
    ) {
        (Some(1), Some(Value::String(_))) => "chat.text",
        (Some(2 | 7), Some(Value::Object(_))) => "chat.photo",
        (Some(4), Some(Value::Object(_))) => "chat.sticker",
        (Some(18), Some(Value::Object(_))) => "chat.video",
        (Some(19), Some(Value::Object(_))) => "chat.file",
        _ => {
            return Ok(crate::store::StoredMessage {
                msg_id: id,
                thread_id,
                sender_id: sender_id.clone(),
                sender_name: record
                    .get("dName")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                text: "[Tin nhắn chưa được hỗ trợ]".into(),
                msg_type: "backup.unknown".into(),
                ts: timestamp,
                is_outgoing: sender_id == "0" || sender_id == account_id,
                raw_json: json!({"backup_record": record, "backup_wire": wire}).to_string(),
            });
        }
    };
    object.remove("content");
    object.insert("msgType".into(), json!(kind));
    object.insert("ts".into(), json!(timestamp));
    if let Some(Value::Object(message)) = object.get_mut("message") {
        if !message.contains_key("href") {
            if let Some(url) = message.get("oriUrl").cloned() {
                message.insert("href".into(), url);
            }
        }
        if !message.contains_key("thumb") {
            if let Some(thumb) = message.get("thumbUrl").cloned() {
                message.insert("thumb".into(), thumb);
            }
        }
    }
    let mut parsed = crate::chat::parse_chat_message(&normalized)
        .ok_or_else(|| anyhow::anyhow!("Không thể đọc tin nhắn"))?;
    if kind == "chat.video" {
        parsed.link_src = Some("Video Zalo".to_owned());
        if !parsed.text.starts_with("[Video]") {
            parsed.text = "[Video]".to_owned();
        }
    }
    let mut stored = crate::store::StoredMessage::from(&parsed);
    stored.msg_id = id;
    stored.thread_id = thread_id;
    stored.is_outgoing = sender_id == "0" || sender_id == account_id;
    stored.sender_id = sender_id;
    stored.msg_type = kind.to_owned();
    let mut metadata = if stored.raw_json.is_empty() {
        json!({})
    } else {
        serde_json::from_str::<Value>(&stored.raw_json)?
    };
    metadata["backup_wire"] = Value::Object(wire);
    stored.raw_json = metadata.to_string();
    Ok(stored)
}

/// Atomically merge validated messages into the local store without replacing existing rows.
///
/// The caller must first verify the backup account and select the correct profile.
///
/// # Errors
/// Rolls back on malformed or unsupported records, missing conversations, identity
/// conflicts, or database errors.
pub fn merge_desktop_records<I>(
    store: &mut crate::store::MessageStore,
    threads: &[crate::store::StoredThread],
    records: I,
    account_id: &str,
) -> Result<usize>
where
    I: IntoIterator<Item = serde_json::Value>,
{
    use rusqlite::{params, OptionalExtension};
    let ids: HashSet<&str> = threads.iter().map(|t| t.thread_id.as_str()).collect();
    if ids.len() != threads.len() || ids.contains("") {
        bail!("Danh sách hội thoại không hợp lệ");
    }
    let tx = store.conn.transaction()?;
    for thread in threads {
        tx.execute(
            "INSERT OR IGNORE INTO threads (thread_id, name, is_group, last_ts) VALUES (?1, ?2, ?3, ?4)",
            params![thread.thread_id, thread.name, thread.is_group as i64, thread.last_ts],
        )?;
    }
    let mut added = 0;
    for record in records {
        let message = parse_desktop_record(&record, account_id)?;
        if !ids.contains(message.thread_id.as_str()) {
            bail!("Tin nhắn không khớp danh sách hội thoại");
        }
        let existing: Option<String> = tx
            .query_row(
                "SELECT thread_id FROM messages WHERE msg_id = ?1",
                [&message.msg_id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(owner) = existing {
            if owner != message.thread_id {
                bail!("Mã tin nhắn bị xung đột giữa các hội thoại");
            }
            continue;
        }
        added += tx.execute(
            "INSERT INTO messages (msg_id, thread_id, sender_id, sender_name, text, msg_type, ts, is_outgoing, raw_json) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![message.msg_id, message.thread_id, message.sender_id, message.sender_name,
                message.text, message.msg_type, message.ts, message.is_outgoing as i64, message.raw_json],
        )?;
    }
    tx.commit()?;
    Ok(added)
}

/// Counts returned after a completed backup import.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackupImportSummary {
    /// Number of new messages inserted.
    pub messages_added: usize,
    /// Number of new local attachments stored.
    pub media_added: usize,
    /// Number of unsupported records retained as placeholders.
    pub unsupported_records: usize,
    /// Number of attachment records without an available matching file.
    pub missing_media: usize,
}

/// Import a validated Desktop TAR into a local message store.
///
/// # Errors
/// Rolls back for unsafe archives, a different account, malformed records, or
/// conflicting message identities.
pub fn import_tar_records<R: Read + std::io::Seek>(
    input: R,
    store: &mut crate::store::MessageStore,
    account_id: &str,
) -> Result<usize> {
    Ok(import_tar_records_report(input, store, account_id)?.messages_added)
}

/// Import a validated archive and return message and media counts.
///
/// # Errors
/// Returns an error if validation or the database transaction fails.
pub fn import_tar_records_report<R: Read + std::io::Seek>(
    input: R,
    store: &mut crate::store::MessageStore,
    account_id: &str,
) -> Result<BackupImportSummary> {
    let verified = VerifiedArchive::new(input, None, None)?;
    import_tar_records_inner(verified, store, account_id, None, None)
}

struct VerifiedArchive<R> {
    source: R,
    hashes: Vec<[u8; 32]>,
    block: zeroize::Zeroizing<Vec<u8>>,
    cached_block: Option<u64>,
    position: u64,
    length: u64,
}

impl<R: Read + Seek> VerifiedArchive<R> {
    const BLOCK_SIZE: u64 = 64 * 1024;

    fn new(mut source: R, uin: Option<&str>, cancel: Option<&AtomicBool>) -> Result<Self> {
        // Include TAR headers, alignment, trailing zero blocks and cipher padding.
        const MAX_SOURCE_BYTES: u64 = MAX_ARCHIVE_BYTES + MAX_ARCHIVE_ENTRIES as u64 * 1024 + 10256;
        source.rewind()?;
        let mut hashes = Vec::new();
        let mut length = 0;
        let mut block = zeroize::Zeroizing::new(Vec::with_capacity(Self::BLOCK_SIZE as usize));
        loop {
            if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                bail!("Đã dừng nhập bản sao lưu");
            }
            block.clear();
            let count = source
                .by_ref()
                .take(Self::BLOCK_SIZE)
                .read_to_end(&mut block)?;
            if length == 0 {
                if let Some(uin) = uin {
                    verify_v2_header(&block, uin)?;
                }
            }
            if count == 0 {
                break;
            }
            length += count as u64;
            if length > MAX_SOURCE_BYTES {
                bail!("Bản sao lưu quá lớn");
            }
            hashes.push(Sha256::digest(&*block).into());
            if count < Self::BLOCK_SIZE as usize {
                break;
            }
        }
        block.resize(Self::BLOCK_SIZE as usize, 0);
        Ok(Self {
            source,
            hashes,
            block,
            cached_block: None,
            position: 0,
            length,
        })
    }
}

impl<R: Read + Seek> Read for VerifiedArchive<R> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if self.position >= self.length || output.is_empty() {
            return Ok(0);
        }
        let block_number = self.position / Self::BLOCK_SIZE;
        let start = block_number * Self::BLOCK_SIZE;
        let size = (self.length - start).min(Self::BLOCK_SIZE) as usize;
        if self.cached_block != Some(block_number) {
            self.cached_block = None;
            self.source.seek(SeekFrom::Start(start))?;
            self.source.read_exact(&mut self.block[..size])?;
            // Release bytes from the verified buffer, never by rereading the source.
            let hash: [u8; 32] = Sha256::digest(&self.block[..size]).into();
            if hash != self.hashes[block_number as usize] {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Bản sao lưu đã thay đổi trong khi đọc",
                ));
            }
            self.cached_block = Some(block_number);
        }
        let offset = (self.position - start) as usize;
        let count = output.len().min(size - offset);
        output[..count].copy_from_slice(&self.block[offset..offset + count]);
        self.position += count as u64;
        Ok(count)
    }
}

impl<R> Seek for VerifiedArchive<R> {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let position = match from {
            SeekFrom::Start(position) => Some(position),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
            SeekFrom::End(offset) => self.length.checked_add_signed(offset),
        };
        self.position =
            position.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek"))?;
        Ok(self.position)
    }
}

struct BackupAsset {
    path: String,
    name: String,
    extension: String,
    offset: u64,
    size: u64,
}

fn import_tar_records_inner<R: Read + Seek>(
    mut input: R,
    store: &mut crate::store::MessageStore,
    account_id: &str,
    cancel: Option<&AtomicBool>,
    progress: Option<&dyn Fn(&str)>,
) -> Result<BackupImportSummary> {
    use rusqlite::{params, OptionalExtension};
    use serde_json::Value;
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader};
    if account_id.is_empty()
        || !account_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        bail!("Mã tài khoản không hợp lệ");
    }
    validate_tar(&mut input)?;
    if let Some(notify) = progress {
        notify("Đang đọc danh sách hội thoại…");
    }
    input.seek(SeekFrom::Start(0))?;
    let mut threads = HashMap::<String, crate::store::StoredThread>::new();
    let mut message_files = 0usize;
    let mut assets: HashMap<String, Vec<BackupAsset>> = HashMap::new();
    {
        let mut archive = tar::Archive::new(&mut input);
        for item in archive.entries_with_seek()?.raw(true) {
            let entry = item?;
            let name = entry.path_bytes();
            let path = std::str::from_utf8(&name)?;
            let root = path.split('/').next().unwrap_or("");
            if root != account_id {
                bail!("Bản sao lưu không thuộc tài khoản hiện tại");
            }
            if !entry.header().entry_type().is_file() {
                continue;
            }
            if path.to_ascii_lowercase().ends_with("_zmessage.zdb") {
                message_files += 1;
                continue;
            }
            if !path.to_ascii_lowercase().ends_with(".zdb") {
                let filename = path.rsplit('/').next().unwrap_or("");
                let stem = filename
                    .rsplit_once('.')
                    .map(|(stem, _)| stem)
                    .unwrap_or(filename);
                let parts: Vec<_> = stem.splitn(4, '_').collect();
                if parts.len() >= 3
                    && parts[..2]
                        .iter()
                        .all(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
                    && numeric_thread_id(parts[2]).is_some()
                    && entry.size() > 0
                    && entry.size() <= MAX_MEDIA_BYTES
                {
                    let prefix = format!(
                        "{}_{}_{}",
                        parts[0],
                        parts[1],
                        numeric_thread_id(parts[2]).unwrap()
                    );
                    let list = assets.entry(prefix).or_default();
                    if list.len() >= 128 {
                        bail!("Quá nhiều tệp phương tiện trùng mã");
                    }
                    list.push(BackupAsset {
                        path: path.to_owned(),
                        name: filename.to_owned(),
                        extension: path.rsplit('.').next().unwrap_or("").to_ascii_lowercase(),
                        offset: entry.raw_file_position(),
                        size: entry.size(),
                    });
                }
                continue;
            }
            let mut reader = BufReader::new(entry);
            loop {
                let mut line = Vec::new();
                let n = reader
                    .by_ref()
                    .take(4 * 1024 * 1024 + 1)
                    .read_until(b'\n', &mut line)?;
                if n == 0 {
                    break;
                }
                if n > 4 * 1024 * 1024 {
                    bail!("Bản ghi sao lưu quá lớn");
                }
                if line.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                let value: Value = serde_json::from_slice(&line)
                    .map_err(|_| anyhow::anyhow!("Dữ liệu hội thoại không hợp lệ"))?;
                let id = match value.get("userId") {
                    Some(Value::String(v)) if !v.is_empty() => v.clone(),
                    Some(Value::Number(v)) => v.to_string(),
                    _ => continue,
                };
                let is_group = value
                    .get("isGroup")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    || value.get("isGroup").and_then(Value::as_i64) == Some(1);
                let t = crate::store::StoredThread {
                    thread_id: id.clone(),
                    name: String::new(),
                    is_group,
                    last_ts: 0,
                    ..Default::default()
                };
                if threads.insert(id, t).is_some() {
                    bail!("Hội thoại bị trùng trong bản sao lưu");
                }
            }
        }
    }
    if threads.is_empty() || message_files != 1 {
        bail!("Không tìm thấy dữ liệu hội thoại hoặc tin nhắn được hỗ trợ");
    }
    input.seek(SeekFrom::Start(0))?;
    if let Some(notify) = progress {
        notify("Đang nhập tin nhắn…");
    }
    let already_scoped = store.backup_account.as_deref() == Some(account_id);
    let tx = store
        .conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let owner: Option<String> = tx
        .query_row("SELECT account_id FROM profile_owner WHERE id=1", [], |r| {
            r.get(0)
        })
        .optional()?;
    match owner {
        Some(owner) if owner != account_id => bail!("Hồ sơ dữ liệu thuộc tài khoản khác"),
        Some(_) => {}
        None => {
            let occupied: bool =
                tx.query_row("SELECT EXISTS(SELECT 1 FROM messages LIMIT 1)", [], |r| {
                    r.get(0)
                })?;
            if occupied && !already_scoped {
                bail!("Lịch sử hiện có chưa xác minh chủ sở hữu; hãy dùng hồ sơ mới");
            }
            tx.execute(
                "INSERT INTO profile_owner(id,account_id) VALUES(1,?1)",
                [account_id],
            )?;
        }
    }
    for thread in threads.values() {
        tx.execute("INSERT OR IGNORE INTO threads (thread_id, name, is_group, last_ts) VALUES (?1, ?2, ?3, ?4)", params![thread.thread_id, thread.name, thread.is_group as i64, thread.last_ts])?;
    }
    let mut report = BackupImportSummary::default();
    let mut wanted = Vec::new();
    let mut assigned_media_ids = HashSet::new();
    let mut projected_media_bytes = 0u64;
    {
        let mut archive = tar::Archive::new(&mut input);
        for item in archive.entries_with_seek()?.raw(true) {
            let entry = item?;
            let name = entry.path_bytes();
            if !entry.header().entry_type().is_file()
                || !std::str::from_utf8(&name)?
                    .to_ascii_lowercase()
                    .ends_with("_zmessage.zdb")
            {
                continue;
            }
            let mut reader = BufReader::new(entry);
            loop {
                let mut line = Vec::new();
                let n = reader
                    .by_ref()
                    .take(4 * 1024 * 1024 + 1)
                    .read_until(b'\n', &mut line)?;
                if n == 0 {
                    break;
                }
                if n > 4 * 1024 * 1024 {
                    bail!("Bản ghi sao lưu quá lớn");
                }
                if line.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                let record: Value = serde_json::from_slice(&line)
                    .map_err(|_| anyhow::anyhow!("Dữ liệu tin nhắn không hợp lệ"))?;
                let mut message = parse_desktop_record(&record, account_id)?;
                // Preserve an existing cross-thread row and assign a stable local
                // identity to the archive record, retaining its original wire ID.
                let original_id = message.msg_id.clone();
                let local_id = crate::store::restored_message_id(&message.thread_id, &original_id);
                let local_exists: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM messages WHERE msg_id=?1)",
                    [&local_id],
                    |r| r.get(0),
                )?;
                let original_owner: Option<String> = tx
                    .query_row(
                        "SELECT thread_id FROM messages WHERE msg_id=?1",
                        [&original_id],
                        |r| r.get(0),
                    )
                    .optional()?;
                if local_exists
                    || original_owner
                        .as_deref()
                        .is_some_and(|owner| owner != message.thread_id)
                {
                    message.msg_id = local_id;
                    let mut metadata = serde_json::from_str::<Value>(&message.raw_json)?;
                    metadata["backup_original_msg_id"] = Value::String(original_id);
                    message.raw_json = metadata.to_string();
                }
                let thread = threads
                    .get(&message.thread_id)
                    .ok_or_else(|| anyhow::anyhow!("Tin nhắn không khớp hội thoại"))?;
                let existing: Option<(String, String, String, bool, String)> = tx
                    .query_row(
                        "SELECT thread_id, COALESCE(text,''), COALESCE(msg_type,''), COALESCE(is_outgoing,0), COALESCE(raw_json,'') FROM messages WHERE msg_id=?1",
                        [&message.msg_id],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
                    )
                    .optional()?;
                if let Some((owner, text, kind, outgoing, raw)) = &existing {
                    if owner != &message.thread_id {
                        bail!("Mã tin nhắn bị xung đột giữa các hội thoại");
                    }
                    let metadata = serde_json::from_str::<Value>(raw).ok();
                    if metadata.as_ref().and_then(|value| value.get("vanished"))
                        == Some(&Value::Bool(true))
                        || text.trim() == crate::chat::VANISH_EXPIRED_TEXT
                        || (*outgoing
                            && (matches!(kind.as_str(), "chat.undo" | "undo")
                                || text.trim() == "[Tin nhắn đã thu hồi]"))
                    {
                        continue;
                    }
                    let rich_metadata = if raw.trim().is_empty() {
                        Some(serde_json::Map::new())
                    } else {
                        metadata.and_then(|value| match value {
                            Value::Object(object) => Some(object),
                            _ => None,
                        })
                    };
                    if let Some(mut rich_metadata) = rich_metadata {
                        if !rich_metadata.contains_key("backup_wire") {
                            let imported: Value = serde_json::from_str(&message.raw_json)?;
                            rich_metadata
                                .insert("backup_wire".to_owned(), imported["backup_wire"].clone());
                            tx.execute(
                                "UPDATE messages SET raw_json=?1 WHERE msg_id=?2",
                                params![Value::Object(rich_metadata).to_string(), message.msg_id],
                            )?;
                        }
                    }
                }
                if message.msg_type == "backup.unknown" {
                    report.unsupported_records += 1;
                }
                let expects_media = matches!(
                    record.get("msgType").and_then(Value::as_i64),
                    Some(2 | 7 | 18 | 19)
                );
                if expects_media {
                    let already: bool = tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM backup_media WHERE msg_id=?1)",
                        [&message.msg_id],
                        |r| r.get(0),
                    )?;
                    if !already && !assigned_media_ids.contains(&message.msg_id) {
                        let is_photo = message.msg_type == "chat.photo";
                        let items = desktop_media_prefix(&record, account_id)
                            .and_then(|prefix| assets.get(&prefix))
                            .into_iter()
                            .flatten()
                            .filter_map(|asset| {
                                let cache_group =
                                    asset.name.splitn(4, '_').nth(2).is_some_and(|part| {
                                        part.starts_with('g') || part.starts_with('G')
                                    });
                                if cache_group != thread.is_group {
                                    return None;
                                }
                                desktop_media_role(&record, account_id, &asset.name)
                                    .map(|role| (role, asset))
                            });
                        let by_role_size_and_path = |(left_role, left): &(
                            DesktopMediaRole,
                            &BackupAsset,
                        ),
                                                     (right_role, right): &(
                            DesktopMediaRole,
                            &BackupAsset,
                        )| {
                            (is_photo.then_some(left_role), left.size, &left.path).cmp(&(
                                is_photo.then_some(right_role),
                                right.size,
                                &right.path,
                            ))
                        };
                        if let Some((_, original)) = items.clone().max_by(by_role_size_and_path) {
                            let preview = if is_photo {
                                items
                                    .filter(|(_, asset)| {
                                        asset.size <= MAX_BACKUP_PREVIEW_BYTES
                                            && matches!(
                                                asset.extension.as_str(),
                                                "jxl" | "jpg" | "jpeg" | "png" | "webp" | "gif"
                                            )
                                    })
                                    .max_by(by_role_size_and_path)
                                    .map(|(_, asset)| asset)
                                    .filter(|asset| asset.path != original.path)
                            } else {
                                None
                            };
                            projected_media_bytes +=
                                original.size + preview.map_or(0, |asset| asset.size);
                            if projected_media_bytes > MAX_ARCHIVE_BYTES {
                                bail!("Tệp phương tiện vượt giới hạn lưu trữ");
                            }
                            assigned_media_ids.insert(message.msg_id.clone());
                            wanted.push((message.msg_id.clone(), original, preview));
                        } else {
                            report.missing_media += 1;
                        }
                    }
                }
                if existing.is_none() {
                    report.messages_added += tx.execute("INSERT INTO messages (msg_id,thread_id,sender_id,sender_name,text,msg_type,ts,is_outgoing,raw_json) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)", params![message.msg_id,message.thread_id,message.sender_id,message.sender_name,message.text,message.msg_type,message.ts,message.is_outgoing as i64,message.raw_json])?;
                    tx.execute(
                        "UPDATE threads SET last_ts=MAX(COALESCE(last_ts,0),?1) WHERE thread_id=?2",
                        params![message.ts, message.thread_id],
                    )?;
                }
                if message.msg_type == "backup.unknown" {
                    tx.execute("INSERT OR IGNORE INTO backup_unknown_records (msg_id,payload) VALUES (?1,?2)", params![message.msg_id, record.to_string()])?;
                }
            }
        }
    }
    if let Some(notify) = progress {
        notify("Đang khôi phục tệp và hình ảnh…");
    }
    for (msg_id, original, preview) in wanted {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            bail!("Đã dừng nhập bản sao lưu");
        }
        let zero_blob = |asset: &BackupAsset| rusqlite::blob::ZeroBlob(asset.size as i32);
        tx.execute(
            "INSERT INTO backup_media (msg_id, data, extension, preview_data) VALUES (?1, ?2, ?3, ?4)",
            params![msg_id, zero_blob(original), original.extension, preview.map(zero_blob)],
        )?;
        let rowid = tx.last_insert_rowid();
        for (column, asset) in [("data", original)]
            .into_iter()
            .chain(preview.map(|asset| ("preview_data", asset)))
        {
            let mut blob = tx.blob_open(
                rusqlite::DatabaseName::Main,
                "backup_media",
                column,
                rowid,
                false,
            )?;
            input.seek(SeekFrom::Start(asset.offset))?;
            if std::io::copy(&mut input.by_ref().take(asset.size), &mut blob)? != asset.size {
                bail!("Tệp phương tiện bị cắt ngắn");
            }
        }
        report.media_added += 1;
    }
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        bail!("Đã dừng nhập bản sao lưu");
    }
    tx.commit()?;
    Ok(report)
}

/// Seekable, in-memory decryption of an encrypted Desktop V2 TAR.
pub struct EncryptedTarReader<'a, R> {
    source: R,
    key: [u8; 32],
    iv: [u8; 16],
    pos: u64,
    len: u64,
    cancel: &'a std::sync::atomic::AtomicBool,
}

impl<R> Drop for EncryptedTarReader<'_, R> {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.key.zeroize();
        self.iv.zeroize();
    }
}

impl<'a, R: Read + std::io::Seek> EncryptedTarReader<'a, R> {
    /// Open and verify a Desktop V2 stream.
    pub fn new(
        mut source: R,
        uin: &str,
        cancel: &'a std::sync::atomic::AtomicBool,
    ) -> Result<Self> {
        use std::io::SeekFrom;
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            bail!("Đã dừng nhập bản sao lưu");
        }
        let size = source.seek(SeekFrom::End(0))?;
        if size < 528 || size % 16 != 0 {
            bail!("Tệp sao lưu bị cắt ngắn");
        }
        source.seek(SeekFrom::Start(0))?;
        let mut header = [0u8; 512];
        source.read_exact(&mut header)?;
        verify_v2_header(&header, uin)?;
        let mut key = [0u8; 32];
        key.copy_from_slice(&Sha256::digest(uin.as_bytes()));
        let mut iv = [0u8; 16];
        iv[..3].copy_from_slice(b"zie");
        iv[3..].copy_from_slice(&uin.as_bytes()[..13]);
        source.seek(SeekFrom::Start(size - 32))?;
        let mut prev = [0u8; 16];
        let mut last = [0u8; 16];
        source.read_exact(&mut prev)?;
        source.read_exact(&mut last)?;
        let tail_len = cbc::Decryptor::<Aes256>::new_from_slices(&key, &prev)
            .map_err(|_| anyhow::anyhow!("Không thể khởi tạo giải mã"))?
            .decrypt_padded_mut::<Pkcs7>(&mut last)
            .map_err(|_| anyhow::anyhow!("Tệp sao lưu bị hỏng"))?
            .len();
        Ok(Self {
            source,
            key,
            iv,
            pos: 0,
            len: size - 16 + tail_len as u64,
            cancel,
        })
    }
}

impl<R: Read + std::io::Seek> Read for EncryptedTarReader<'_, R> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        use std::io::{Error, ErrorKind, SeekFrom};
        if self.cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(Error::new(ErrorKind::Other, "cancelled"));
        }
        if self.pos >= self.len || out.is_empty() {
            return Ok(0);
        }
        let count = out.len().min(64 * 1024).min((self.len - self.pos) as usize);
        let start = self.pos / 16 * 16;
        let offset = (self.pos - start) as usize;
        let bytes = (offset + count + 15) / 16 * 16;
        let mut previous = self.iv;
        if start > 0 {
            self.source.seek(SeekFrom::Start(start - 16))?;
            self.source.read_exact(&mut previous)?;
        }
        self.source.seek(SeekFrom::Start(start))?;
        let mut buffer = vec![0u8; bytes];
        self.source.read_exact(&mut buffer)?;
        cbc::Decryptor::<Aes256>::new_from_slices(&self.key, &previous)
            .map_err(|_| Error::new(ErrorKind::InvalidData, "cipher"))?
            .decrypt_padded_mut::<NoPadding>(&mut buffer)
            .map_err(|_| Error::new(ErrorKind::InvalidData, "cipher"))?;
        out[..count].copy_from_slice(&buffer[offset..offset + count]);
        use zeroize::Zeroize;
        buffer.zeroize();
        self.pos += count as u64;
        Ok(count)
    }
}

impl<R: Read + std::io::Seek> std::io::Seek for EncryptedTarReader<'_, R> {
    fn seek(&mut self, from: std::io::SeekFrom) -> std::io::Result<u64> {
        use std::io::{Error, ErrorKind, SeekFrom};
        let next = match from {
            SeekFrom::Start(n) => n as i128,
            SeekFrom::End(n) => self.len as i128 + n as i128,
            SeekFrom::Current(n) => self.pos as i128 + n as i128,
        };
        if next < 0 || next > u64::MAX as i128 {
            return Err(Error::new(ErrorKind::InvalidInput, "seek"));
        }
        self.pos = next as u64;
        Ok(self.pos)
    }
}

/// Import a V2 backup without creating a plaintext staging file.
///
/// # Errors
/// Returns an error for cancellation, invalid ciphertext, account mismatch,
/// invalid archive data, or a transactional database failure.
pub fn import_encrypted_backup<R: Read + std::io::Seek>(
    source: R,
    uin: &str,
    account_id: &str,
    store: &mut crate::store::MessageStore,
    _staging_dir: &std::path::Path,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<usize> {
    Ok(import_encrypted_backup_with_report(source, uin, account_id, store, cancel)?.messages_added)
}

/// Import an encrypted archive and return message and media counts.
///
/// # Errors
/// Returns an error for cancellation, invalid data, or a database failure.
pub fn import_encrypted_backup_with_report<R: Read + std::io::Seek>(
    source: R,
    uin: &str,
    account_id: &str,
    store: &mut crate::store::MessageStore,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<BackupImportSummary> {
    import_encrypted_backup_inner(source, uin, account_id, store, cancel, None)
}

/// Import an encrypted backup while reporting non-sensitive phase descriptions.
///
/// # Errors
/// Returns an error for cancellation, invalid data, or a database failure.
pub fn import_encrypted_backup_with_progress<R: Read + std::io::Seek>(
    source: R,
    uin: &str,
    account_id: &str,
    store: &mut crate::store::MessageStore,
    cancel: &std::sync::atomic::AtomicBool,
    progress: &dyn Fn(&str),
) -> Result<BackupImportSummary> {
    import_encrypted_backup_inner(source, uin, account_id, store, cancel, Some(progress))
}

fn import_encrypted_backup_inner(
    source: impl Read + Seek,
    uin: &str,
    account_id: &str,
    store: &mut crate::store::MessageStore,
    cancel: &AtomicBool,
    progress: Option<&dyn Fn(&str)>,
) -> Result<BackupImportSummary> {
    if let Some(notify) = progress {
        notify("Đang kiểm tra bản sao lưu…");
    }
    let verified = VerifiedArchive::new(source, Some(uin), Some(cancel))?;
    let reader = EncryptedTarReader::new(verified, uin, cancel)?;
    import_tar_records_inner(reader, store, account_id, Some(cancel), progress)
}

fn numeric_thread_id(value: &str) -> Option<&str> {
    let value = value
        .strip_prefix('g')
        .or_else(|| value.strip_prefix('G'))
        .unwrap_or(value);
    (!value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())).then_some(value)
}
fn desktop_media_prefix(record: &serde_json::Value, account_id: &str) -> Option<String> {
    let get = |key: &str| match record.get(key)? {
        serde_json::Value::String(v) => Some(v.clone()),
        serde_json::Value::Number(v) => Some(v.to_string()),
        _ => None,
    };
    let client = get("cliMsgId")?;
    let mut sender = get("fromUid")?;
    let mut thread = get("toUid")?;
    if sender == "0" {
        sender = account_id.to_owned();
    }
    if thread == "0" {
        thread = account_id.to_owned();
    }
    if [&client, &sender]
        .iter()
        .any(|s| s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    Some(format!("{client}_{sender}_{}", numeric_thread_id(&thread)?))
}

/// Match a Desktop cache filename to the message identity and one of its media URLs.
pub fn desktop_media_matches(record: &serde_json::Value, account_id: &str, filename: &str) -> bool {
    desktop_media_role(record, account_id, filename).is_some()
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum DesktopMediaRole {
    Thumbnail,
    Link,
    Normal,
    Hd,
    Original,
}

fn desktop_media_role(
    record: &serde_json::Value,
    account_id: &str,
    filename: &str,
) -> Option<DesktopMediaRole> {
    use serde_json::Value;
    let identity = |key: &str| match record.get(key) {
        Some(Value::String(v)) => Some(v.clone()),
        Some(Value::Number(v)) => Some(v.to_string()),
        _ => None,
    };
    let (Some(client), Some(mut sender), Some(mut thread)) =
        (identity("cliMsgId"), identity("fromUid"), identity("toUid"))
    else {
        return None;
    };
    if sender == "0" {
        sender = account_id.to_owned();
    }
    if thread == "0" {
        thread = account_id.to_owned();
    }
    if [&client, &sender]
        .iter()
        .any(|s| s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    let thread = numeric_thread_id(&thread)?;
    let wire_g = crate::chat::group_wire_id(thread);
    let variants = [
        thread.to_owned(),
        wire_g.clone(),
        wire_g.to_ascii_uppercase(),
    ];
    if matches!(record.get("msgType").and_then(Value::as_i64), Some(18 | 19)) {
        for variant in &variants {
            let exact = format!("{client}_{sender}_{variant}.");
            if let Some(ext) = filename.strip_prefix(&exact) {
                if !ext.is_empty()
                    && ext.len() <= 12
                    && ext.bytes().all(|b| b.is_ascii_alphanumeric())
                {
                    return Some(DesktopMediaRole::Original);
                }
            }
        }
    }
    let message = record.get("message")?.as_object()?;
    for (field, role) in [
        ("oriUrl", DesktopMediaRole::Original),
        ("hdUrl", DesktopMediaRole::Hd),
        ("normalUrl", DesktopMediaRole::Normal),
        ("href", DesktopMediaRole::Link),
        ("thumbUrl", DesktopMediaRole::Thumbnail),
    ] {
        let Some(url) = message.get(field).and_then(Value::as_str) else {
            continue;
        };
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            continue;
        }
        for variant in &variants {
            let prefix = format!(
                "{client}_{sender}_{variant}_{}.",
                crate::crypto::md5_hex(url)
            );
            if let Some(ext) = filename.strip_prefix(&prefix) {
                if matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "jxl"
                        | "jpg"
                        | "jpeg"
                        | "png"
                        | "webp"
                        | "gif"
                        | "mp4"
                        | "mov"
                        | "mkv"
                        | "aac"
                        | "mp3"
                ) {
                    return Some(role);
                }
            }
        }
    }
    None
}

/// Decode a bounded backup image, including JPEG XL, to RGBA pixels.
///
/// # Errors
/// Rejects malformed, unsupported, or oversized images.
pub fn decode_backup_image(bytes: &[u8]) -> Result<image::RgbaImage> {
    const MAX_PIXELS: u64 = 16_000_000;
    if bytes.len() as u64 > MAX_BACKUP_PREVIEW_BYTES {
        bail!("Hình ảnh quá lớn");
    }
    let jxl = bytes.starts_with(&[0xff, 0x0a])
        || bytes.starts_with(&[0, 0, 0, 12, b'J', b'X', b'L', b' ', 13, 10, 135, 10]);
    if jxl {
        let tracker = jxl_oxide::AllocTracker::with_limit(128 * 1024 * 1024);
        let decoder = jxl_oxide::JxlImage::builder()
            .alloc_tracker(tracker)
            .read(std::io::Cursor::new(bytes))
            .map_err(|_| anyhow::anyhow!("Không thể đọc hình ảnh JXL"))?;
        let (width, height) = (decoder.width(), decoder.height());
        if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_PIXELS {
            bail!("Kích thước hình ảnh không được hỗ trợ");
        }
        let render = decoder
            .render_frame(0)
            .map_err(|_| anyhow::anyhow!("Không thể giải mã hình ảnh JXL"))?;
        let mut stream = render.stream();
        let (width, height, channels) =
            (stream.width(), stream.height(), stream.channels() as usize);
        if !(1..=4).contains(&channels) || u64::from(width) * u64::from(height) > MAX_PIXELS {
            bail!("Số kênh hoặc kích thước hình ảnh không được hỗ trợ");
        }
        let mut pixels = vec![0u8; width as usize * height as usize * channels];
        if stream.write_to_buffer(&mut pixels) != pixels.len() {
            bail!("Hình ảnh không hoàn chỉnh");
        }
        let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
        for pixel in pixels.chunks_exact(channels) {
            match channels {
                1 => rgba.extend_from_slice(&[pixel[0], pixel[0], pixel[0], 255]),
                2 => rgba.extend_from_slice(&[pixel[0], pixel[0], pixel[0], pixel[1]]),
                3 => rgba.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 255]),
                4 => rgba.extend_from_slice(pixel),
                _ => unreachable!(),
            }
        }
        return image::RgbaImage::from_raw(width, height, rgba)
            .ok_or_else(|| anyhow::anyhow!("Hình ảnh không hợp lệ"));
    }
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(10000);
    limits.max_image_height = Some(10000);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    let img = reader
        .decode()
        .map_err(|_| anyhow::anyhow!("Không thể giải mã hình ảnh"))?;
    if u64::from(img.width()) * u64::from(img.height()) > MAX_PIXELS {
        bail!("Kích thước hình ảnh không được hỗ trợ");
    }
    Ok(img.to_rgba8())
}

/// Stream a recovered attachment to a caller-owned destination.
///
/// # Errors
/// Returns an error if the attachment does not exist or reading or writing fails.
pub fn copy_backup_media<W: Write>(
    store: &crate::store::MessageStore,
    msg_id: &str,
    mut out: W,
) -> Result<u64> {
    let rowid: i64 = store.conn.query_row(
        "SELECT rowid FROM backup_media WHERE msg_id=?1",
        [msg_id],
        |r| r.get(0),
    )?;
    let mut blob = store.conn.blob_open(
        rusqlite::DatabaseName::Main,
        "backup_media",
        "data",
        rowid,
        true,
    )?;
    Ok(std::io::copy(&mut blob, &mut out)?)
}

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use std::path::{Path, PathBuf};

/// File extension of ctdozlite own backups. Deliberately distinct from the
/// official Zalo `.zl.zip` extension.
pub const OWN_BACKUP_EXTENSION: &str = "ctdozlite-backup";
/// Magic bytes identifying a ctdozlite own backup file.
pub const OWN_BACKUP_MAGIC: &[u8; 4] = b"CTZB";
/// Current own-backup format version (the byte after [`OWN_BACKUP_MAGIC`]).
pub const OWN_BACKUP_VERSION: u8 = 1;

const OWN_HEADER_LEN: usize = 33;
const OWN_CHUNK_PLAIN_MAX: usize = 1024 * 1024;
const OWN_TAG_LEN: usize = 16;
const OWN_MIN_PASSWORD_CHARS: usize = 8;
const OWN_MAX_PASSWORD_CHARS: usize = 256;
const OWN_MAX_KDF_ITERATIONS: u32 = 5_000_000;
const OWN_MANIFEST_FORMAT: &str = "ctdozlite-backup";
const OWN_STORE_ENTRY: &str = "store.sqlite";
const OWN_MANIFEST_ENTRY: &str = "manifest.json";

/// Manifest entry describing the snapshotted SQLite store inside an own backup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnBackupStoreEntry {
    /// Relative ZIP path of the snapshot (always `store.sqlite` in v1).
    pub path: String,
    /// Lowercase hex SHA-256 of the uncompressed snapshot bytes.
    pub sha256_hex: String,
    /// Uncompressed snapshot size in bytes.
    pub size: u64,
}

/// Manifest entry describing one `backup_media` blob pair inside an own backup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnBackupMediaEntry {
    /// Owning message id in the local store.
    pub msg_id: String,
    /// Sanitized lowercase blob extension (`bin` when the stored one is unusable).
    pub extension: String,
    /// Relative ZIP path of the main media bytes.
    pub path: String,
    /// Lowercase hex SHA-256 of the main media bytes.
    pub sha256_hex: String,
    /// Main media size in bytes.
    pub size: u64,
    /// Relative ZIP path of the preview bytes, when the store had a preview.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_path: Option<String>,
    /// Lowercase hex SHA-256 of the preview bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_sha256_hex: Option<String>,
    /// Preview size in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_size: Option<u64>,
}

/// `manifest.json` inside an own backup ZIP (authenticated by the outer GCM).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnBackupManifest {
    /// Always [`OWN_BACKUP_EXTENSION`] value (`ctdozlite-backup`) in v1.
    pub format: String,
    /// Own format version, matching [`OWN_BACKUP_VERSION`].
    pub format_version: u32,
    /// Account the snapshot belongs to; restore must match it.
    pub account_id: String,
    /// Export time as Unix seconds.
    pub created_at_unix: i64,
    /// Snapshotted SQLite store entry.
    pub store: OwnBackupStoreEntry,
    /// Media entries, sorted by `msg_id`.
    pub media: Vec<OwnBackupMediaEntry>,
    /// Message rows in the snapshot.
    pub message_count: u64,
    /// Thread rows in the snapshot.
    pub thread_count: u64,
}

/// Counts returned after a completed own-backup export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnBackupExportReport {
    /// Destination path the finished backup was renamed to.
    pub dest: PathBuf,
    /// Encrypted file size in bytes.
    pub bytes_written: u64,
    /// Thread rows included in the snapshot.
    pub threads: u64,
    /// Message rows included in the snapshot.
    pub messages: u64,
    /// Media blob pairs included from `backup_media`.
    pub media_files: usize,
}

/// Counts returned after a completed own-backup restore.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OwnBackupImportReport {
    /// New thread rows inserted.
    pub threads_added: usize,
    /// New message rows inserted.
    pub messages_added: usize,
    /// Media blob rows restored.
    pub media_added: usize,
}

/// Temporary staging directory removed on drop (snapshot/ZIP plaintext must
/// not linger after export or restore).
struct OwnStagingDir(PathBuf);

impl Drop for OwnStagingDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn own_random_hex(bytes: usize) -> Result<String> {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).map_err(|_| anyhow::anyhow!("Không tạo được dữ liệu ngẫu nhiên"))?;
    Ok(buf.iter().fold(String::with_capacity(bytes * 2), |mut acc, b| {
        use std::fmt::Write;
        let _ = write!(acc, "{b:02x}");
        acc
    }))
}

fn make_own_staging_dir(parent: &Path) -> Result<OwnStagingDir> {
    std::fs::create_dir_all(parent)
        .map_err(|_| anyhow::anyhow!("Không tạo được thư mục tạm cho bản sao lưu"))?;
    let dir = parent.join(format!(
        ".ctdozlite-backup-{}-{}",
        std::process::id(),
        own_random_hex(8)?
    ));
    std::fs::create_dir(&dir)
        .map_err(|_| anyhow::anyhow!("Không tạo được thư mục tạm cho bản sao lưu"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(OwnStagingDir(dir))
}

fn own_unix_now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn validate_own_password(password: &str) -> Result<()> {
    let chars = password.chars().count();
    if !(OWN_MIN_PASSWORD_CHARS..=OWN_MAX_PASSWORD_CHARS).contains(&chars) {
        bail!("Mật khẩu bản sao lưu phải có từ 8 đến 256 ký tự");
    }
    Ok(())
}

fn own_backup_key(
    password: &str,
    salt: &[u8],
    iterations: u32,
) -> Result<zeroize::Zeroizing<[u8; 32]>> {
    validate_own_password(password)?;
    if !(crate::app_lock::MIN_ITERATIONS..=OWN_MAX_KDF_ITERATIONS).contains(&iterations) {
        bail!("Tham số mã hóa bản sao lưu không hợp lệ");
    }
    Ok(zeroize::Zeroizing::new(
        crate::app_lock::pbkdf2_hmac_sha256(password.as_bytes(), salt, iterations),
    ))
}

fn own_chunk_nonce(prefix: &[u8; 8], counter: u32) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[..8].copy_from_slice(prefix);
    nonce[8..].copy_from_slice(&counter.to_be_bytes());
    nonce
}

fn own_chunk_aad(header: &[u8], counter: u64, is_final: bool) -> Vec<u8> {
    let mut aad = Vec::with_capacity(header.len() + 9);
    aad.extend_from_slice(header);
    aad.extend_from_slice(&counter.to_le_bytes());
    aad.push(u8::from(is_final));
    aad
}

fn sha256_hex_of_bytes(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .fold(String::with_capacity(64), |mut acc, b| {
            use std::fmt::Write;
            let _ = write!(acc, "{b:02x}");
            acc
        })
}

/// Encrypt a ZIP payload into the own `CTZB` v1 container.
///
/// `input_len` must be the exact plaintext length so the final chunk can be
/// bound with `is_final` AAD. Returns the encrypted byte count written. The
/// password is only fed to PBKDF2; it is never logged or persisted.
///
/// # Errors
/// Returns an error for a short/long password, out-of-range iteration count,
/// CSPRNG or I/O failure, or cancellation.
pub fn encrypt_own_backup<R: Read, W: Write>(
    mut input: R,
    input_len: u64,
    password: &str,
    kdf_iterations: u32,
    out: &mut W,
    cancel: &AtomicBool,
) -> Result<u64> {
    let mut salt = [0u8; 16];
    getrandom::fill(&mut salt)
        .map_err(|_| anyhow::anyhow!("Không tạo được dữ liệu ngẫu nhiên"))?;
    let mut nonce_prefix = [0u8; 8];
    getrandom::fill(&mut nonce_prefix)
        .map_err(|_| anyhow::anyhow!("Không tạo được dữ liệu ngẫu nhiên"))?;
    let mut header = Vec::with_capacity(OWN_HEADER_LEN);
    header.extend_from_slice(OWN_BACKUP_MAGIC);
    header.push(OWN_BACKUP_VERSION);
    header.extend_from_slice(&kdf_iterations.to_le_bytes());
    header.extend_from_slice(&salt);
    header.extend_from_slice(&nonce_prefix);
    let key = own_backup_key(password, &salt, kdf_iterations)?;
    let cipher = Aes256Gcm::new_from_slice(&*key)
        .map_err(|_| anyhow::anyhow!("Không thể khởi tạo mã hóa bản sao lưu"))?;
    out.write_all(&header)?;
    let mut written = header.len() as u64;
    let mut remaining = input_len;
    let mut counter: u64 = 0;
    let mut buf = vec![0u8; OWN_CHUNK_PLAIN_MAX];
    loop {
        if cancel.load(Ordering::Relaxed) {
            bail!("Đã dừng xuất bản sao lưu");
        }
        let to_read = (remaining as usize).min(OWN_CHUNK_PLAIN_MAX);
        let mut filled = 0usize;
        while filled < to_read {
            let n = input.read(&mut buf[filled..to_read])?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        if filled < to_read {
            bail!("Tệp sao lưu tạm bị cắt ngắn");
        }
        remaining -= filled as u64;
        let is_final = remaining == 0;
        let nonce_counter = u32::try_from(counter)
            .map_err(|_| anyhow::anyhow!("Bản sao lưu quá lớn"))?;
        let nonce = own_chunk_nonce(&nonce_prefix, nonce_counter);
        let aad = own_chunk_aad(&header, counter, is_final);
        let ciphertext = cipher
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: &buf[..filled],
                    aad: &aad,
                },
            )
            .map_err(|_| anyhow::anyhow!("Không thể mã hóa bản sao lưu"))?;
        out.write_all(&(ciphertext.len() as u32).to_le_bytes())?;
        out.write_all(&ciphertext)?;
        written += 4 + ciphertext.len() as u64;
        if is_final {
            return Ok(written);
        }
        counter += 1;
    }
}

/// Decrypt an own `CTZB` v1 container produced by [`encrypt_own_backup`].
///
/// `input_len` must be the exact ciphertext length. Any wrong password,
/// tampering or truncation yields a single generic error (GCM tag failure
/// and framing errors are indistinguishable to the caller by design).
///
/// # Errors
/// Returns an error for bad magic/version, out-of-range KDF parameters,
/// truncated or oversized chunks, authentication failure, I/O error, or
/// cancellation.
pub fn decrypt_own_backup<R: Read, W: Write>(
    mut input: R,
    input_len: u64,
    password: &str,
    out: &mut W,
    cancel: &AtomicBool,
) -> Result<()> {
    if input_len < (OWN_HEADER_LEN + 4 + OWN_TAG_LEN) as u64 {
        bail!("Tệp sao lưu quá ngắn hoặc bị hỏng");
    }
    let mut header = [0u8; OWN_HEADER_LEN];
    input.read_exact(&mut header)?;
    if &header[..4] != OWN_BACKUP_MAGIC {
        bail!("Đây không phải bản sao lưu của ctdozlite");
    }
    if header[4] != OWN_BACKUP_VERSION {
        bail!("Phiên bản bản sao lưu ctdozlite không được hỗ trợ");
    }
    let iterations = u32::from_le_bytes([header[5], header[6], header[7], header[8]]);
    let mut salt = [0u8; 16];
    salt.copy_from_slice(&header[9..25]);
    let mut nonce_prefix = [0u8; 8];
    nonce_prefix.copy_from_slice(&header[25..33]);
    let key = own_backup_key(password, &salt, iterations)?;
    let cipher = Aes256Gcm::new_from_slice(&*key)
        .map_err(|_| anyhow::anyhow!("Mật khẩu không đúng hoặc tệp sao lưu bị hỏng"))?;
    let mut consumed = OWN_HEADER_LEN as u64;
    let mut counter: u64 = 0;
    let mut len_buf = [0u8; 4];
    while consumed < input_len {
        if cancel.load(Ordering::Relaxed) {
            bail!("Đã dừng nhập bản sao lưu");
        }
        input.read_exact(&mut len_buf)?;
        consumed += 4;
        let ct_len = u32::from_le_bytes(len_buf) as usize;
        if !(OWN_TAG_LEN..=OWN_CHUNK_PLAIN_MAX + OWN_TAG_LEN).contains(&ct_len) {
            bail!("Mật khẩu không đúng hoặc tệp sao lưu bị hỏng");
        }
        if consumed + ct_len as u64 > input_len {
            bail!("Mật khẩu không đúng hoặc tệp sao lưu bị hỏng");
        }
        let mut ciphertext = vec![0u8; ct_len];
        input.read_exact(&mut ciphertext)?;
        consumed += ct_len as u64;
        let is_final = consumed == input_len;
        let nonce_counter = u32::try_from(counter)
            .map_err(|_| anyhow::anyhow!("Mật khẩu không đúng hoặc tệp sao lưu bị hỏng"))?;
        let nonce = own_chunk_nonce(&nonce_prefix, nonce_counter);
        let aad = own_chunk_aad(&header, counter, is_final);
        let plaintext = cipher
            .decrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: &ciphertext,
                    aad: &aad,
                },
            )
            .map_err(|_| anyhow::anyhow!("Mật khẩu không đúng hoặc tệp sao lưu bị hỏng"))?;
        out.write_all(&plaintext)?;
        counter += 1;
    }
    if counter == 0 || consumed != input_len {
        bail!("Mật khẩu không đúng hoặc tệp sao lưu bị hỏng");
    }
    Ok(())
}

/// Whether `table` exists; `table` is always one of this module's literals.
fn own_table_exists(conn: &rusqlite::Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [table],
        |row| row.get(0),
    )
    .unwrap_or(false)
}

/// Whether `table.column` exists; both arguments are this module's literals.
fn own_column_exists(conn: &rusqlite::Connection, table: &str, column: &str) -> bool {
    conn.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM pragma_table_info('{table}') WHERE name='{column}')"),
        [],
        |row| row.get(0),
    )
    .unwrap_or(false)
}

/// Take a consistent snapshot with `VACUUM INTO`. This is the SQLite online
/// snapshot mechanism: it never copies the live database file bytes, so a
/// hot WAL database cannot produce a torn backup. `dest` must not exist.
fn snapshot_store_vacuum_into(conn: &rusqlite::Connection, dest: &Path) -> Result<()> {
    if dest.exists() {
        bail!("Tệp chụp dữ liệu tạm đã tồn tại");
    }
    let raw = dest
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("Đường dẫn tạm không hợp lệ"))?;
    let escaped = raw.replace('\'', "''");
    conn.execute_batch(&format!("VACUUM INTO '{escaped}'"))?;
    Ok(())
}

fn own_media_extension(extension: &str) -> String {
    let cleaned: String = extension
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(12)
        .collect();
    if cleaned.is_empty() {
        "bin".to_owned()
    } else {
        cleaned
    }
}

fn own_media_entry_name(msg_id: &str, extension: &str, preview: bool) -> String {
    let stem = sha256_hex_of_bytes(msg_id.as_bytes());
    if preview {
        format!("media/{stem}.preview.{extension}")
    } else {
        format!("media/{stem}.{extension}")
    }
}

/// Stream `src` into ZIP entry writer `dst`, hashing and counting as it goes.
///
/// # Errors
/// Returns an error on I/O failure or cancellation.
fn copy_hashing_to_zip<W: Write>(
    dst: &mut W,
    src: &mut impl Read,
    cancel: &AtomicBool,
) -> Result<(String, u64)> {
    let mut hasher = Sha256::new();
    let mut total: u64 = 0;
    let mut buf = [0u8; 64 * 1024];
    loop {
        if cancel.load(Ordering::Relaxed) {
            bail!("Đã dừng xuất bản sao lưu");
        }
        let n = src.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
        dst.write_all(&buf[..n])?;
    }
    let sha256_hex = hasher
        .finalize()
        .iter()
        .fold(String::with_capacity(64), |mut acc, b| {
            use std::fmt::Write;
            let _ = write!(acc, "{b:02x}");
            acc
        });
    Ok((sha256_hex, total))
}

/// Stream one ZIP entry into an SQLite blob, verifying size and SHA-256.
///
/// # Errors
/// Returns an error for a missing entry, hash/size mismatch, I/O failure,
/// or cancellation.
fn stream_zip_entry_to_blob(
    archive: &mut zip::ZipArchive<std::fs::File>,
    path: &str,
    expected_sha256: &str,
    expected_size: u64,
    blob: &mut rusqlite::blob::Blob<'_>,
    cancel: &AtomicBool,
) -> Result<()> {
    let mut entry = archive
        .by_name(path)
        .map_err(|_| anyhow::anyhow!("Bản sao lưu bị hỏng sau khi giải mã"))?;
    let mut hasher = Sha256::new();
    let mut total: u64 = 0;
    let mut buf = [0u8; 64 * 1024];
    loop {
        if cancel.load(Ordering::Relaxed) {
            bail!("Đã dừng nhập bản sao lưu");
        }
        let n = entry.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
        if total > expected_size {
            bail!("Tệp phương tiện sao lưu bị hỏng");
        }
        blob.write_all(&buf[..n])?;
    }
    let sha256_hex = hasher
        .finalize()
        .iter()
        .fold(String::with_capacity(64), |mut acc, b| {
            use std::fmt::Write;
            let _ = write!(acc, "{b:02x}");
            acc
        });
    if total != expected_size || sha256_hex != expected_sha256 {
        bail!("Tệp phương tiện sao lưu bị hỏng");
    }
    Ok(())
}

/// Export the account store to an own password-protected `.ctdozlite-backup`.
///
/// Runs entirely off the UI thread (caller uses `spawn_blocking` via
/// `WorkerCmd`): `VACUUM INTO` snapshot first, then ZIP, then chunked
/// AES-256-GCM encryption into a sibling temp file that is renamed over
/// `dest` only on complete success. `backup_media` blobs are streamed into
/// manifest-listed ZIP entries and then removed from the snapshot copy, so
/// media bytes are stored once, never twice. The password is never logged,
/// persisted, or embedded in the archive; it only feeds the PBKDF2 key.
///
/// # Errors
/// Returns an error for an invalid account/password/destination extension,
/// snapshot or I/O failure, cancellation, or encryption failure. On error
/// any partial temp destination is removed and `dest` is left untouched
/// (except when a pre-existing `dest` had to be replaced on Windows-style
/// rename semantics: the temp file is renamed only after full success).
pub fn export_own_backup(
    store: &crate::store::MessageStore,
    account_id: &str,
    password: &str,
    dest: &Path,
    cancel: &AtomicBool,
    progress: &dyn Fn(&str),
) -> Result<OwnBackupExportReport> {
    if account_id.is_empty()
        || !account_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        bail!("Mã tài khoản không hợp lệ");
    }
    validate_own_password(password)?;
    if dest.extension().and_then(|e| e.to_str()) != Some(OWN_BACKUP_EXTENSION) {
        bail!("Tệp sao lưu của ctdozlite phải có đuôi .ctdozlite-backup");
    }
    let staging_parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let staging = make_own_staging_dir(staging_parent)?;
    let snapshot_path = staging.0.join(OWN_STORE_ENTRY);
    progress("Đang chụp dữ liệu cục bộ…");
    snapshot_store_vacuum_into(&store.conn, &snapshot_path)?;

    let snap = rusqlite::Connection::open(&snapshot_path)?;
    snap.busy_timeout(std::time::Duration::from_millis(5000))?;
    let message_count: u64 = snap.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))?;
    let thread_count: u64 = snap.query_row("SELECT COUNT(*) FROM threads", [], |r| r.get(0))?;
    let has_media_table = own_table_exists(&snap, "backup_media");
    let has_preview_col = has_media_table && own_column_exists(&snap, "backup_media", "preview_data");
    let mut media_keys: Vec<(String, String)> = Vec::new();
    if has_media_table {
        let mut stmt = snap.prepare(
            "SELECT msg_id, extension FROM backup_media ORDER BY msg_id LIMIT ?1",
        )?;
        let mut rows = stmt.query([MAX_ARCHIVE_ENTRIES as i64 + 1])?;
        while let Some(row) = rows.next()? {
            media_keys.push((row.get(0)?, row.get(1)?));
        }
        if media_keys.len() > MAX_ARCHIVE_ENTRIES {
            bail!("Bản sao lưu có quá nhiều tệp phương tiện");
        }
    }

    progress("Đang đóng gói dữ liệu và tệp phương tiện…");
    let zip_path = staging.0.join("payload.zip");
    {
        let zip_file = std::fs::File::create(&zip_path)?;
        let mut writer = zip::ZipWriter::new(zip_file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        let media_options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        let mut media_entries = Vec::with_capacity(media_keys.len());
        for (msg_id, raw_ext) in &media_keys {
            let extension = own_media_extension(raw_ext);
            let rowid: i64 =
                snap.query_row("SELECT rowid FROM backup_media WHERE msg_id=?1", [msg_id], |r| {
                    r.get(0)
                })?;
            let path = own_media_entry_name(msg_id, &extension, false);
            writer.start_file(&path, media_options)?;
            let (sha256_hex, size) = {
                let mut blob = snap.blob_open(
                    rusqlite::DatabaseName::Main,
                    "backup_media",
                    "data",
                    rowid,
                    true,
                )?;
                copy_hashing_to_zip(&mut writer, &mut blob, cancel)?
            };
            let (preview_path, preview_sha256_hex, preview_size) = if has_preview_col {
                let preview_len: Option<i64> = snap.query_row(
                    "SELECT length(preview_data) FROM backup_media WHERE msg_id=?1",
                    [msg_id],
                    |r| r.get(0),
                )?;
                match preview_len {
                    Some(len) if len > 0 => {
                        let p_path = own_media_entry_name(msg_id, &extension, true);
                        writer.start_file(&p_path, media_options)?;
                        let mut blob = snap.blob_open(
                            rusqlite::DatabaseName::Main,
                            "backup_media",
                            "preview_data",
                            rowid,
                            true,
                        )?;
                        let (p_hash, p_size) = copy_hashing_to_zip(&mut writer, &mut blob, cancel)?;
                        (Some(p_path), Some(p_hash), Some(p_size))
                    }
                    _ => (None, None, None),
                }
            } else {
                (None, None, None)
            };
            media_entries.push(OwnBackupMediaEntry {
                msg_id: msg_id.clone(),
                extension,
                path,
                sha256_hex,
                size,
                preview_path,
                preview_sha256_hex,
                preview_size,
            });
        }
        if has_media_table {
            snap.execute_batch("DELETE FROM backup_media")?;
            snap.execute_batch("VACUUM")?;
        }
        writer.start_file(OWN_STORE_ENTRY, options)?;
        let (store_sha256, store_size) = {
            let mut src = std::fs::File::open(&snapshot_path)?;
            copy_hashing_to_zip(&mut writer, &mut src, cancel)?
        };
        let manifest = OwnBackupManifest {
            format: OWN_MANIFEST_FORMAT.to_owned(),
            format_version: u32::from(OWN_BACKUP_VERSION),
            account_id: account_id.to_owned(),
            created_at_unix: own_unix_now_secs(),
            store: OwnBackupStoreEntry {
                path: OWN_STORE_ENTRY.to_owned(),
                sha256_hex: store_sha256.clone(),
                size: store_size,
            },
            media: media_entries.clone(),
            message_count,
            thread_count,
        };
        writer.start_file(OWN_MANIFEST_ENTRY, options)?;
        let manifest_bytes = serde_json::to_vec_pretty(&manifest)
            .map_err(|_| anyhow::anyhow!("Không tạo được manifest sao lưu"))?;
        writer.write_all(&manifest_bytes)?;
        writer.finish()?;
    }

    progress("Đang mã hóa bản sao lưu…");
    let zip_len = std::fs::metadata(&zip_path)?.len();
    let tmp_dest = {
        let mut os = dest.as_os_str().to_owned();
        os.push(format!(".tmp-{}", own_random_hex(8)?));
        PathBuf::from(os)
    };
    let encrypt_result = (|| -> Result<u64> {
        let mut src = std::fs::File::open(&zip_path)?;
        let mut out = std::fs::File::create(&tmp_dest)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            out.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        let written = encrypt_own_backup(
            &mut src,
            zip_len,
            password,
            crate::app_lock::DEFAULT_ITERATIONS,
            &mut out,
            cancel,
        )?;
        out.sync_all()?;
        Ok(written)
    })();
    let bytes_written = match encrypt_result {
        Ok(written) => written,
        Err(error) => {
            let _ = std::fs::remove_file(&tmp_dest);
            return Err(error);
        }
    };
    if cfg!(windows) && dest.exists() {
        std::fs::remove_file(dest)?;
    }
    if let Err(error) = std::fs::rename(&tmp_dest, dest) {
        let _ = std::fs::remove_file(&tmp_dest);
        return Err(error.into());
    }
    Ok(OwnBackupExportReport {
        dest: dest.to_path_buf(),
        bytes_written,
        threads: thread_count,
        messages: message_count,
        media_files: media_keys.len(),
    })
}

/// Caller-supplied context for [`import_own_backup`]: which account the
/// snapshot belongs to, where staging happens, and how to observe the merge.
pub struct OwnBackupImportContext<'a> {
    pub account_id: &'a str,
    pub staging_dir: &'a Path,
    pub cancel: &'a AtomicBool,
    pub progress: &'a dyn Fn(&str),
}

/// Restore an own `CTZB` v1 backup into `store`, merging through the same
/// tables the Desktop TAR importer writes (`threads`, `messages`,
/// `backup_media`, `backup_unknown_records`, `profile_owner`).
///
/// The ZIP and manifest are fully authenticated (outer AES-GCM) and every
/// entry's size/SHA-256 is verified against the manifest before its bytes
/// merge. Existing rows are preserved (`INSERT OR IGNORE` semantics), and
/// the whole merge runs in one transaction: any failure rolls back.
///
/// # Errors
/// Returns an error for wrong password, tampered/truncated input, manifest
/// mismatch, a different account, unsafe/inconsistent snapshot contents,
/// cancellation, or database failure.
pub fn import_own_backup<R: Read>(
    input: R,
    input_len: u64,
    password: &str,
    store: &mut crate::store::MessageStore,
    context: OwnBackupImportContext<'_>,
) -> Result<OwnBackupImportReport> {
    let OwnBackupImportContext {
        account_id,
        staging_dir,
        cancel,
        progress,
    } = context;
    use rusqlite::{params, OptionalExtension};
    if account_id.is_empty()
        || !account_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        bail!("Mã tài khoản không hợp lệ");
    }
    validate_own_password(password)?;
    let staging = make_own_staging_dir(staging_dir)?;
    let zip_path = staging.0.join("payload.zip");
    progress("Đang giải mã bản sao lưu…");
    {
        let mut out = std::fs::File::create(&zip_path)?;
        decrypt_own_backup(input, input_len, password, &mut out, cancel)?;
        out.sync_all()?;
    }
    let zip_file = std::fs::File::open(&zip_path)?;
    let mut archive = zip::ZipArchive::new(zip_file)
        .map_err(|_| anyhow::anyhow!("Bản sao lưu bị hỏng sau khi giải mã"))?;
    if archive.len() > MAX_ARCHIVE_ENTRIES {
        bail!("Bản sao lưu có quá nhiều tệp");
    }
    let manifest: OwnBackupManifest = {
        let mut entry = archive
            .by_name(OWN_MANIFEST_ENTRY)
            .map_err(|_| anyhow::anyhow!("Bản sao lưu thiếu manifest"))?;
        if entry.size() > 16 * 1024 * 1024 {
            bail!("Manifest bản sao lưu quá lớn");
        }
        let mut buf = Vec::new();
        entry.by_ref().take(16 * 1024 * 1024 + 1).read_to_end(&mut buf)?;
        if buf.len() > 16 * 1024 * 1024 {
            bail!("Manifest bản sao lưu quá lớn");
        }
        serde_json::from_slice(&buf)
            .map_err(|_| anyhow::anyhow!("Manifest bản sao lưu bị hỏng"))?
    };
    if manifest.format != OWN_MANIFEST_FORMAT || manifest.format_version != u32::from(OWN_BACKUP_VERSION) {
        bail!("Định dạng bản sao lưu ctdozlite không được hỗ trợ");
    }
    if manifest.account_id != account_id {
        bail!("Bản sao lưu không thuộc tài khoản hiện tại");
    }
    if manifest.store.path != OWN_STORE_ENTRY || manifest.store.size > MAX_ARCHIVE_BYTES {
        bail!("Dữ liệu sao lưu không hợp lệ");
    }
    {
        let mut seen_paths: HashSet<String> = HashSet::new();
        seen_paths.insert(OWN_STORE_ENTRY.to_owned());
        seen_paths.insert(OWN_MANIFEST_ENTRY.to_owned());
        for entry in &manifest.media {
            if entry.size > MAX_MEDIA_BYTES
                || entry.preview_size.is_some_and(|s| s > MAX_MEDIA_BYTES)
                || entry.extension != own_media_extension(&entry.extension)
                || !seen_paths.insert(entry.path.clone())
                || entry.preview_path.as_ref().is_some_and(|p| !seen_paths.insert(p.clone()))
            {
                bail!("Manifest bản sao lưu không hợp lệ");
            }
        }
    }

    let snapshot_path = staging.0.join(OWN_STORE_ENTRY);
    {
        let mut entry = archive
            .by_name(&manifest.store.path)
            .map_err(|_| anyhow::anyhow!("Bản sao lưu bị hỏng sau khi giải mã"))?;
        let mut hasher = Sha256::new();
        let mut total: u64 = 0;
        let mut out = std::fs::File::create(&snapshot_path)?;
        let mut buf = [0u8; 64 * 1024];
        loop {
            if cancel.load(Ordering::Relaxed) {
                bail!("Đã dừng nhập bản sao lưu");
            }
            let n = entry.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            total += n as u64;
            if total > manifest.store.size {
                bail!("Dữ liệu sao lưu bị hỏng");
            }
            out.write_all(&buf[..n])?;
        }
        let sha256_hex = hasher
            .finalize()
            .iter()
            .fold(String::with_capacity(64), |mut acc, b| {
                use std::fmt::Write;
                let _ = write!(acc, "{b:02x}");
                acc
            });
        if total != manifest.store.size || sha256_hex != manifest.store.sha256_hex {
            bail!("Dữ liệu sao lưu bị hỏng");
        }
    }

    progress("Đang nhập tin nhắn và hội thoại…");
    let snap = rusqlite::Connection::open(&snapshot_path)?;
    if !own_table_exists(&snap, "messages") || !own_table_exists(&snap, "threads") {
        bail!("Dữ liệu sao lưu không hợp lệ");
    }
    let already_scoped = store.backup_account.as_deref() == Some(account_id);
    let tx = store
        .conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let owner: Option<String> = tx
        .query_row("SELECT account_id FROM profile_owner WHERE id=1", [], |r| {
            r.get(0)
        })
        .optional()?;
    match owner {
        Some(owner) if owner != account_id => bail!("Hồ sơ dữ liệu thuộc tài khoản khác"),
        Some(_) => {}
        None => {
            let occupied: bool =
                tx.query_row("SELECT EXISTS(SELECT 1 FROM messages LIMIT 1)", [], |r| {
                    r.get(0)
                })?;
            if occupied && !already_scoped {
                bail!("Lịch sử hiện có chưa xác minh chủ sở hữu; hãy dùng hồ sơ mới");
            }
            tx.execute(
                "INSERT INTO profile_owner(id,account_id) VALUES(1,?1)",
                [account_id],
            )?;
        }
    }
    let mut report = OwnBackupImportReport::default();
    {
        let mut stmt = snap.prepare(
            "SELECT thread_id, COALESCE(name,''), COALESCE(is_group,0), COALESCE(last_ts,0) FROM threads",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let thread_id: String = row.get(0)?;
            let name: String = row.get(1)?;
            let is_group: i64 = row.get(2)?;
            let last_ts: i64 = row.get(3)?;
            report.threads_added += tx.execute(
                "INSERT OR IGNORE INTO threads (thread_id, name, is_group, last_ts) VALUES (?1, ?2, ?3, ?4)",
                params![thread_id, name, is_group, last_ts],
            )?;
        }
    }
    {
        let mut stmt = snap.prepare(
            "SELECT COALESCE(msg_id,''), COALESCE(thread_id,''), COALESCE(sender_id,''), COALESCE(sender_name,''), COALESCE(text,''), COALESCE(msg_type,''), COALESCE(ts,0), COALESCE(is_outgoing,0), COALESCE(raw_json,'') FROM messages",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let msg_id: String = row.get(0)?;
            let thread_id: String = row.get(1)?;
            let sender_id: String = row.get(2)?;
            let sender_name: String = row.get(3)?;
            let text: String = row.get(4)?;
            let msg_type: String = row.get(5)?;
            let ts: i64 = row.get(6)?;
            let is_outgoing: i64 = row.get(7)?;
            let raw_json: String = row.get(8)?;
            if msg_id.is_empty() || thread_id.is_empty() {
                bail!("Dữ liệu sao lưu không hợp lệ");
            }
            report.messages_added += tx.execute(
                "INSERT OR IGNORE INTO messages (msg_id,thread_id,sender_id,sender_name,text,msg_type,ts,is_outgoing,raw_json) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                params![msg_id, thread_id, sender_id, sender_name, text, msg_type, ts, is_outgoing, raw_json],
            )?;
        }
    }
    if own_table_exists(&snap, "backup_unknown_records")
        && own_table_exists(&tx, "backup_unknown_records")
    {
        let mut stmt = snap.prepare("SELECT msg_id, payload FROM backup_unknown_records")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let msg_id: String = row.get(0)?;
            let payload: String = row.get(1)?;
            tx.execute(
                "INSERT OR IGNORE INTO backup_unknown_records (msg_id,payload) SELECT ?1,?2 WHERE EXISTS(SELECT 1 FROM messages WHERE msg_id=?1)",
                params![msg_id, payload],
            )?;
        }
    }

    progress("Đang khôi phục tệp và hình ảnh…");
    let target_has_preview = own_column_exists(&tx, "backup_media", "preview_data");
    for entry in &manifest.media {
        if cancel.load(Ordering::Relaxed) {
            bail!("Đã dừng nhập bản sao lưu");
        }
        let message_exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM messages WHERE msg_id=?1)",
            [&entry.msg_id],
            |r| r.get(0),
        )?;
        if !message_exists {
            continue;
        }
        let already: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM backup_media WHERE msg_id=?1)",
            [&entry.msg_id],
            |r| r.get(0),
        )?;
        if already {
            continue;
        }
        let use_preview = target_has_preview
            && entry.preview_path.is_some()
            && entry.preview_sha256_hex.is_some()
            && entry.preview_size.is_some();
        if use_preview {
            tx.execute(
                "INSERT INTO backup_media (msg_id, data, extension, preview_data) VALUES (?1, ?2, ?3, ?4)",
                params![
                    entry.msg_id,
                    rusqlite::blob::ZeroBlob(entry.size as i32),
                    entry.extension,
                    rusqlite::blob::ZeroBlob((entry.preview_size.unwrap_or(0)) as i32)
                ],
            )?;
        } else {
            tx.execute(
                "INSERT INTO backup_media (msg_id, data, extension) VALUES (?1, ?2, ?3)",
                params![
                    entry.msg_id,
                    rusqlite::blob::ZeroBlob(entry.size as i32),
                    entry.extension
                ],
            )?;
        }
        let rowid = tx.last_insert_rowid();
        {
            let mut blob = tx.blob_open(
                rusqlite::DatabaseName::Main,
                "backup_media",
                "data",
                rowid,
                false,
            )?;
            stream_zip_entry_to_blob(
                &mut archive,
                &entry.path,
                &entry.sha256_hex,
                entry.size,
                &mut blob,
                cancel,
            )?;
        }
        if use_preview {
            let mut blob = tx.blob_open(
                rusqlite::DatabaseName::Main,
                "backup_media",
                "preview_data",
                rowid,
                false,
            )?;
            stream_zip_entry_to_blob(
                &mut archive,
                entry.preview_path.as_deref().unwrap_or_default(),
                entry.preview_sha256_hex.as_deref().unwrap_or_default(),
                entry.preview_size.unwrap_or(0),
                &mut blob,
                cancel,
            )?;
        }
        report.media_added += 1;
    }
    tx.commit()?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const PASSWORD: &str = "correct horse battery";
    const ACCOUNT: &str = "acct1";

    fn cancelled() -> AtomicBool {
        AtomicBool::new(false)
    }

    fn sample_store() -> crate::store::MessageStore {
        let store = crate::store::MessageStore::open(":memory:").unwrap();
        store
            .conn
            .execute(
                "INSERT INTO threads (thread_id, name, is_group, last_ts) VALUES ('t1', 'Alice', 0, 100)",
                [],
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO messages (msg_id, thread_id, sender_id, sender_name, text, msg_type, ts, is_outgoing, raw_json) VALUES ('m1', 't1', 'u1', 'Alice', 'xin chào', 'chat.text', 100, 0, '{}')",
                [],
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO backup_media (msg_id, data, extension, preview_data) VALUES (?1, ?2, 'jpg', ?3)",
                rusqlite::params!["m1", b"fake-jpeg-bytes".as_slice(), b"thumb".as_slice()],
            )
            .unwrap();
        store
    }

    fn export_sample(dir: &Path) -> (PathBuf, Vec<u8>) {
        let store = sample_store();
        let dest = dir.join(format!("backup.{OWN_BACKUP_EXTENSION}"));
        let report = export_own_backup(
            &store,
            ACCOUNT,
            PASSWORD,
            &dest,
            &cancelled(),
            &|_| {},
        )
        .unwrap();
        assert_eq!(report.messages, 1);
        assert_eq!(report.threads, 1);
        assert_eq!(report.media_files, 1);
        let bytes = std::fs::read(&dest).unwrap();
        assert_eq!(bytes.len() as u64, report.bytes_written);
        assert!(!bytes.windows(PASSWORD.len()).any(|w| w == PASSWORD.as_bytes()));
        (dest, bytes)
    }

    #[test]
    fn own_backup_roundtrip_restores_messages_and_media() {
        let dir = tempfile::tempdir().unwrap();
        let (_dest, bytes) = export_sample(dir.path());
        let mut target = crate::store::MessageStore::open(":memory:").unwrap();
        let report = import_own_backup(
            Cursor::new(bytes.clone()),
            bytes.len() as u64,
            PASSWORD,
            &mut target,
            OwnBackupImportContext {
                account_id: ACCOUNT,
                staging_dir: dir.path(),
                cancel: &cancelled(),
                progress: &|_| {},
            },
        )
        .unwrap();
        assert_eq!(report.threads_added, 1);
        assert_eq!(report.messages_added, 1);
        assert_eq!(report.media_added, 1);
        let text: String = target
            .conn
            .query_row("SELECT text FROM messages WHERE msg_id='m1'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(text, "xin chào");
        let blob: Vec<u8> = target
            .conn
            .query_row("SELECT data FROM backup_media WHERE msg_id='m1'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(blob, b"fake-jpeg-bytes");
    }

    #[test]
    fn own_backup_wrong_password_rejected_and_target_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let (_dest, bytes) = export_sample(dir.path());
        let mut target = crate::store::MessageStore::open(":memory:").unwrap();
        let result = import_own_backup(
            Cursor::new(bytes.clone()),
            bytes.len() as u64,
            "wrong password entirely",
            &mut target,
            OwnBackupImportContext {
                account_id: ACCOUNT,
                staging_dir: dir.path(),
                cancel: &cancelled(),
                progress: &|_| {},
            },
        );
        assert!(result.is_err());
        let count: i64 = target
            .conn
            .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn own_backup_zip_structure_matches_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let (_dest, bytes) = export_sample(dir.path());
        assert!(bytes.starts_with(OWN_BACKUP_MAGIC));
        assert_eq!(bytes[4], OWN_BACKUP_VERSION);
        let mut plain = Vec::new();
        decrypt_own_backup(
            Cursor::new(bytes.clone()),
            bytes.len() as u64,
            PASSWORD,
            &mut plain,
            &cancelled(),
        )
        .unwrap();
        assert!(!plain.windows(PASSWORD.len()).any(|w| w == PASSWORD.as_bytes()));
        let mut archive = zip::ZipArchive::new(Cursor::new(plain)).unwrap();
        let mut names = Vec::new();
        for i in 0..archive.len() {
            names.push(archive.by_index(i).unwrap().name().unwrap().into_owned());
        }
        let manifest_bytes = {
            let mut entry = archive.by_name(OWN_MANIFEST_ENTRY).unwrap();
            let mut buf = Vec::new();
            entry.read_to_end(&mut buf).unwrap();
            buf
        };
        let manifest: OwnBackupManifest = serde_json::from_slice(&manifest_bytes).unwrap();
        assert_eq!(manifest.format, OWN_MANIFEST_FORMAT);
        assert_eq!(manifest.account_id, ACCOUNT);
        assert_eq!(manifest.message_count, 1);
        assert_eq!(manifest.thread_count, 1);
        assert_eq!(manifest.media.len(), 1);
        assert!(names.contains(&manifest.store.path));
        let store_bytes = {
            let mut entry = archive.by_name(&manifest.store.path).unwrap();
            let mut buf = Vec::new();
            entry.read_to_end(&mut buf).unwrap();
            buf
        };
        assert_eq!(store_bytes.len() as u64, manifest.store.size);
        assert_eq!(sha256_hex_of_bytes(&store_bytes), manifest.store.sha256_hex);
        assert!(store_bytes.starts_with(b"SQLite format 3"));
        let snapshot_file = dir.path().join("snapshot.sqlite");
        std::fs::write(&snapshot_file, &store_bytes).unwrap();
        let snapshot = rusqlite::Connection::open(&snapshot_file).unwrap();
        let duplicated_media: i64 = snapshot
            .query_row("SELECT COUNT(*) FROM backup_media", [], |row| row.get(0))
            .unwrap();
        assert_eq!(duplicated_media, 0);
        let media = &manifest.media[0];
        assert!(names.contains(&media.path));
        let media_bytes = {
            let mut entry = archive.by_name(&media.path).unwrap();
            let mut buf = Vec::new();
            entry.read_to_end(&mut buf).unwrap();
            buf
        };
        assert_eq!(media_bytes, b"fake-jpeg-bytes");
        assert_eq!(media_bytes.len() as u64, media.size);
        assert_eq!(sha256_hex_of_bytes(&media_bytes), media.sha256_hex);
    }

    #[test]
    fn own_backup_rejects_short_password() {
        let dir = tempfile::tempdir().unwrap();
        let store = sample_store();
        let dest = dir.path().join(format!("short.{OWN_BACKUP_EXTENSION}"));
        let result = export_own_backup(&store, ACCOUNT, "short", &dest, &cancelled(), &|_| {});
        assert!(result.is_err());
        assert!(!dest.exists());
    }

    #[test]
    fn own_backup_rejects_tampered_ciphertext() {
        let dir = tempfile::tempdir().unwrap();
        let (_dest, mut bytes) = export_sample(dir.path());
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0xff;
        let mut out = Vec::new();
        let result = decrypt_own_backup(
            Cursor::new(bytes.clone()),
            bytes.len() as u64,
            PASSWORD,
            &mut out,
            &cancelled(),
        );
        assert!(result.is_err());
    }

    #[test]
    fn own_backup_import_rejects_unsanitized_media_extension() {
        let dir = tempfile::tempdir().unwrap();
        let (_dest, bytes) = export_sample(dir.path());
        let mut plain = Vec::new();
        decrypt_own_backup(
            Cursor::new(bytes.clone()),
            bytes.len() as u64,
            PASSWORD,
            &mut plain,
            &cancelled(),
        )
        .unwrap();
        let mut archive = zip::ZipArchive::new(Cursor::new(plain)).unwrap();
        let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i).unwrap();
            let name = entry.name().unwrap().into_owned();
            let mut data = Vec::new();
            entry.read_to_end(&mut data).unwrap();
            entries.push((name, data));
        }
        drop(archive);
        for (name, data) in &mut entries {
            if name == OWN_MANIFEST_ENTRY {
                let mut manifest: OwnBackupManifest = serde_json::from_slice(data).unwrap();
                assert_eq!(manifest.media.len(), 1);
                manifest.media[0].extension = "JPG!".to_owned();
                *data = serde_json::to_vec(&manifest).unwrap();
            }
        }
        let mut zip_bytes = Vec::new();
        {
            let mut writer = zip::ZipWriter::new(Cursor::new(&mut zip_bytes));
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            for (name, data) in &entries {
                writer.start_file(name, options).unwrap();
                writer.write_all(data).unwrap();
            }
            writer.finish().unwrap();
        }
        let mut tampered = Vec::new();
        encrypt_own_backup(
            Cursor::new(zip_bytes.clone()),
            zip_bytes.len() as u64,
            PASSWORD,
            crate::app_lock::DEFAULT_ITERATIONS,
            &mut tampered,
            &cancelled(),
        )
        .unwrap();
        let mut target = crate::store::MessageStore::open(":memory:").unwrap();
        let result = import_own_backup(
            Cursor::new(tampered.clone()),
            tampered.len() as u64,
            PASSWORD,
            &mut target,
            OwnBackupImportContext {
                account_id: ACCOUNT,
                staging_dir: dir.path(),
                cancel: &cancelled(),
                progress: &|_| {},
            },
        );
        assert!(result.is_err());
        let count: i64 = target
            .conn
            .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }
}
