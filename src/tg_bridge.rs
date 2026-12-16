//! Telegram ↔ Zalo bridge (`--tg-bridge`).
//!
//! Chat with Zalo counterparts entirely from Telegram; Telegram keeps files
//! forever, local disk is only a transfer buffer with a fixed quota.
//!
//! - Zalo → Telegram: hook into the agent poll loop; new messages (+attachments)
//!   download to `data_dir/bridge/<tid>/` then forward via Bot API.
//! - Telegram → Zalo: long-poll updates, filter echo (`via_bridge`), send via
//!   existing Zalo APIs (chunked upload with resume offsets).
//! - `bridge_files` SQLite table maps msg ↔ path ↔ tg_file_id ↔ zalo_url.
//!   Quota LRU evicts files (keeps rows); a lone file bigger than free space
//!   is refused up front.
//!
//! Auth: `TELEGRAM_BOT_TOKEN` env (or `zlite --auth` Keychain in later step);
//! only `TELEGRAM_OWNER_ID` may control the bridge.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// `"<tg_chat_id>:<zalo_thread_id>,..."` (tg side may be `chat_id/topic_id`).
pub type TopicMap = HashMap<String, String>;

pub fn parse_topic_map(s: &str) -> TopicMap {
    let mut m = TopicMap::new();
    for pair in s.split(',') {
        if let Some((a, b)) = pair.split_once(':') {
            let (a, b) = (a.trim().to_string(), b.trim().to_string());
            if !a.is_empty() && !b.is_empty() {
                m.insert(a, b);
            }
        }
    }
    m
}

/// Default 10 GiB buffer quota.
pub const DEFAULT_QUOTA_BYTES: u64 = 10 * 1024 * 1024 * 1024;

/// Byte cap for one media file downloaded through the bridge in either direction.
///
/// The value reuses the forward-photo bound in `chat` (32 MiB): it stays below
/// Telegram's 50 MB document-upload limit while keeping one bridge download
/// from buffering an unbounded sender-controlled stream in RAM.
pub const BRIDGE_MEDIA_MAX_BYTES: usize = crate::chat::FORWARD_PHOTO_MAX_BYTES;

/// Fallback component used when an untrusted file name has no usable final component.
pub const BRIDGE_FALLBACK_FILE_NAME: &str = "file.bin";

/// Parse the raw `--tg-owner` argument value.
///
/// An absent or unparseable value yields `0`, which
/// [`bridge_owner_is_configured`] rejects whenever the bridge is requested.
pub fn tg_owner_from_arg(value: Option<&str>) -> i64 {
    value.and_then(|v| v.parse::<i64>().ok()).unwrap_or(0)
}

/// Whether an owner id has been configured at all.
///
/// Telegram user ids are non-zero, so `0` (absent or unparseable) is never a
/// configured owner.
pub fn bridge_owner_is_configured(owner_id: i64) -> bool {
    owner_id != 0
}

/// Whether `sender_id` may act as the configured bridge owner.
///
/// The gate fails closed: a missing owner (`0`) or a missing sender (`0`)
/// never passes, and only an exact match with the configured owner does.
pub fn owner_gate_allows(owner_id: i64, sender_id: i64) -> bool {
    bridge_owner_is_configured(owner_id) && sender_id == owner_id
}

/// Reduce an untrusted file name to its final path component.
///
/// Both `/` and `\` separate components, so traversal segments and absolute
/// prefixes are dropped; a name with no usable component falls back to
/// [`BRIDGE_FALLBACK_FILE_NAME`].
pub fn sanitize_bridge_file_name(name: &str) -> String {
    let normalized = name.replace('\\', "/");
    let component = std::path::Path::new(&normalized)
        .file_name()
        .and_then(|component| component.to_str())
        .unwrap_or_default()
        .trim();
    if component.is_empty() || component == "." || component == ".." {
        BRIDGE_FALLBACK_FILE_NAME.to_string()
    } else {
        component.to_string()
    }
}

/// Whether a sender-controlled Zalo media URL may be fetched by the bridge.
///
/// Delegates to the shared external-URL gate in `chat` so the bridge never
/// develops its own, diverging notion of a safe destination.
pub fn bridge_media_url_allowed(url: &str) -> bool {
    crate::chat::is_safe_external_image_url(url)
}

/// Confirmed outcome of one Telegram `getUpdates` batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeBatchAdvance {
    /// Update ids confirmed as successfully processed, in batch order.
    pub confirmed_update_ids: Vec<i64>,
    /// Offset to persist and to pass to the next `getUpdates` call.
    ///
    /// This is the next update id Telegram should deliver, matching the
    /// existing `tg_offset` storage semantics.
    pub next_offset: i64,
}

/// Decide which updates of one batch may be marked seen and where the
/// persisted offset may advance.
///
/// Updates are considered in order. Each success is confirmed and moves the
/// offset to `update_id + 1`. The first failure stops the scan: the offset
/// becomes that failed update id, so redelivery starts there, and no later
/// update in the batch is confirmed.
pub fn bridge_batch_advance(results: &[(i64, bool)], current_offset: i64) -> BridgeBatchAdvance {
    let mut confirmed_update_ids = Vec::new();
    let mut next_offset = current_offset;
    for &(update_id, success) in results {
        if success {
            confirmed_update_ids.push(update_id);
            next_offset = next_offset.max(update_id.saturating_add(1));
        } else {
            next_offset = next_offset.max(update_id);
            break;
        }
    }
    BridgeBatchAdvance {
        confirmed_update_ids,
        next_offset,
    }
}

pub fn bridge_dir(data_dir: &std::path::Path, thread_id: &str) -> PathBuf {
    // Sanitize thread id for a directory name.
    let safe: String = thread_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    data_dir.join("bridge").join(safe)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BridgeFile {
    pub msg_id: String,
    pub thread_id: String,
    pub path: String,
    pub tg_file_id: String,
    pub zalo_url: String,
    pub bytes: u64,
    pub offset: u64,
    pub done: bool,
    pub last_access: i64,
}

/// Ensure `bytes_needed` fit in quota: LRU-evict finished files (oldest
/// `last_access` first) until usage drops to 70%, skipping in-progress ones.
/// Returns Err when even empty quota cannot fit (single file too big).
pub fn ensure_quota(
    store: &mut crate::store::MessageStore,
    quota_bytes: u64,
    bytes_needed: u64,
) -> Result<()> {
    if bytes_needed > quota_bytes {
        anyhow::bail!("file quá lớn cho quota ({bytes_needed} > {quota_bytes} byte)");
    }
    let mut files = store.bridge_files_all()?;
    let mut used: u64 = files.iter().map(|f| f.bytes).sum();
    if used + bytes_needed <= quota_bytes {
        return Ok(());
    }
    files.sort_by_key(|f| f.last_access);
    let target = quota_bytes * 70 / 100;
    for f in files {
        if used + bytes_needed <= target {
            break;
        }
        if !f.done {
            continue; // never evict an in-progress upload
        }
        let _ = std::fs::remove_file(&f.path);
        store.bridge_file_delete(&f.msg_id)?;
        used = used.saturating_sub(f.bytes);
    }
    if used + bytes_needed > quota_bytes {
        anyhow::bail!("quota đầy ngay cả sau khi xả LRU");
    }
    Ok(())
}

/// Minimal Telegram Bot API client (long-poll + send). No extra deps.
#[derive(Debug, Clone)]
pub struct TgClient {
    pub base: String,
    pub token: String,
    client: reqwest::Client,
}

impl TgClient {
    pub fn new(token: &str) -> Result<Self> {
        if token.trim().is_empty() {
            anyhow::bail!("thiếu TELEGRAM_BOT_TOKEN");
        }
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(60))
            .build()?;
        Ok(Self {
            base: "https://api.telegram.org".into(),
            token: token.trim().to_string(),
            client,
        })
    }

    fn url(&self, method: &str) -> String {
        format!("{}/bot{}/{method}", self.base, self.token)
    }

    pub async fn get_updates(&self, offset: i64, timeout_secs: u64) -> Result<Vec<TgUpdate>> {
        let resp = self
            .client
            .get(self.url("getUpdates"))
            .query(&[("offset", offset.to_string()), ("timeout", timeout_secs.to_string())])
            .send()
            .await?;
        if !resp.status().is_success() {
            anyhow::bail!("telegram getUpdates HTTP {}", resp.status());
        }
        let v: serde_json::Value = resp.json().await?;
        if v.get("ok").and_then(|o| o.as_bool()) != Some(true) {
            anyhow::bail!("telegram getUpdates ok=false");
        }
        let out = v
            .get("result")
            .and_then(|r| r.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|u| serde_json::from_value::<TgUpdate>(u.clone()).ok())
                    .collect()
            })
            .unwrap_or_default();
        Ok(out)
    }

    /// Create a forum topic, returns topic id. Requires supergroup with forum enabled.
    pub async fn create_topic(&self, chat: &str, name: &str) -> Result<i64> {
        let resp = self
            .client
            .post(self.url("createForumTopic"))
            .json(&serde_json::json!({"chat_id": chat, "name": name}))
            .send()
            .await?;
        let v: serde_json::Value = resp.json().await?;
        v.pointer("/result/message_thread_id")
            .and_then(|m| m.as_i64())
            .ok_or_else(|| anyhow::anyhow!("createForumTopic failed: {}", v.to_string().chars().take(200).collect::<String>()))
    }

}


/// Outbound Telegram job — queued to preserve order + survive rate-limits.
/// Album grouping (PR2) batches adjacent photo jobs before flushing.
#[derive(Debug, Clone)]
pub enum TgJob {
    Text {
        chat: String,
        thread: Option<i64>,
        text: String,
        reply_to: Option<i64>,
    },
    File {
        chat: String,
        thread: Option<i64>,
        path: String,
        caption: String,
        is_photo: bool,
    },
}

impl TgJob {
    fn key(&self) -> String {
        match self {
            TgJob::Text { chat, thread, .. } => format!("{chat}:{}", thread.unwrap_or(0)),
            TgJob::File { chat, thread, .. } => format!("{chat}:{}", thread.unwrap_or(0)),
        }
    }
}

/// Serial sender: 1 worker, FIFO per chat+thread, retry with backoff on 429/5xx.
/// Returned TG msg ids in order (0 = failed after retries, logged not lost silently).
pub async fn flush_queue(tg: &TgClient, jobs: Vec<TgJob>, dry_run: bool) -> Vec<i64> {
    use std::collections::HashMap;
    // Group preserving first-seen order.
    let mut order: Vec<String> = Vec::new();
    let mut by_key: HashMap<String, Vec<TgJob>> = HashMap::new();
    for j in jobs {
        let k = j.key();
        if !by_key.contains_key(&k) {
            order.push(k.clone());
        }
        by_key.entry(k).or_default().push(j);
    }
    let mut out = Vec::new();
    for k in order {
        let list = by_key.remove(&k).unwrap_or_default();
        for job in list {
            let r = send_job_with_retry(tg, &job, dry_run).await;
            match r {
                Ok(mid) => out.push(mid),
                Err(e) => {
                    eprintln!("[bridge] tg send FAIL {k}: {e}");
                    out.push(0);
                }
            }
        }
    }
    out
}

async fn send_job_with_retry(tg: &TgClient, job: &TgJob, dry_run: bool) -> Result<i64> {
    if dry_run {
        match job {
            TgJob::Text { chat, thread, text, .. } => {
                println!("[bridge dry] TG.send chat={chat} topic={thread:?} :: {}", text.chars().take(80).collect::<String>());
            }
            TgJob::File { chat, thread, path, caption, .. } => {
                println!("[bridge dry] TG.sendFile chat={chat} topic={thread:?} {path} :: {caption}");
            }
        }
        return Ok(-1);
    }
    let mut wait_ms = 1000u64;
    for attempt in 0..5 {
        let r = match job {
            TgJob::Text { chat, thread, text, reply_to } => {
                tg.send_text(chat, *thread, text, *reply_to).await
            }
            TgJob::File { chat, thread, path, caption, is_photo } => {
                tg.send_file(chat, *thread, std::path::Path::new(path), caption, *is_photo)
                    .await
                    .map(|(mid, _)| mid)
            }
        };
        match r {
            Ok(mid) => return Ok(mid),
            Err(e) => {
                let s = e.to_string();
                let retryable = s.contains("429") || s.contains("500") || s.contains("502") || s.contains("503") || s.contains("timeout");
                if !retryable || attempt == 4 {
                    return Err(e);
                }
                tokio::time::sleep(std::time::Duration::from_millis(wait_ms)).await;
                wait_ms = (wait_ms * 2).min(16_000);
            }
        }
    }
    unreachable!()
}

impl TgClient {
    /// True if chat is a forum supergroup (topics available).
    pub async fn is_forum(&self, chat: &str) -> bool {
        let resp = match self.client.get(self.url("getChat")).query(&[("chat_id", chat)]).send().await {
            Ok(r) => r,
            Err(_) => return false,
        };
        let v: serde_json::Value = resp.json().await.unwrap_or(serde_json::Value::Null);
        v.pointer("/result/is_forum").and_then(|b| b.as_bool()).unwrap_or(false)
    }

    pub async fn send_text(&self, chat: &str, thread: Option<i64>, text: &str, reply_to: Option<i64>) -> Result<i64> {
        let mut body = serde_json::json!({"chat_id": chat, "text": text});
        if let Some(t) = thread {
            body["message_thread_id"] = t.into();
        }
        if let Some(r) = reply_to {
            body["reply_parameters"] = serde_json::json!({"message_id": r});
        }
        let resp = self.client.post(self.url("sendMessage")).json(&body).send().await?;
        Self::msg_id(&resp.json::<serde_json::Value>().await?)
    }

    /// Guess MIME from extension (offline-safe, no extra deps).
    pub fn guess_mime(path: &std::path::Path) -> String {
        match path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str()
        {
            "png" => "image/png",
            "jpg" | "jpeg" => "image/jpeg",
            "gif" => "image/gif",
            "webp" => "image/webp",
            "mp4" => "video/mp4",
            "pdf" => "application/pdf",
            "zip" => "application/zip",
            _ => "application/octet-stream",
        }
        .to_string()
    }

    /// Hand-built multipart/form-data (avoids reqwest `multipart` feature).
    fn multipart_body(
        boundary: &str,
        fields: &[(&str, &str)],
        file_field: &str,
        fname: &str,
        mime: &str,
        bytes: &[u8],
    ) -> Vec<u8> {
        let mut b = Vec::with_capacity(bytes.len() + 512);
        for (k, v) in fields {
            b.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n").as_bytes());
        }
        b.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{file_field}\"; filename=\"{fname}\"\r\nContent-Type: {mime}\r\n\r\n").as_bytes(),
        );
        b.extend_from_slice(bytes);
        b.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        b
    }

    pub async fn send_file(
        &self,
        chat: &str,
        thread: Option<i64>,
        path: &std::path::Path,
        caption: &str,
        is_photo: bool,
    ) -> Result<(i64, String)> {
        let bytes = std::fs::read(path)
            .with_context(|| format!("đọc file bridge {}", path.display()))?;
        let fname = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file.bin")
            .to_string();
        let mime = Self::guess_mime(path);
        let boundary = format!("zlite{:x}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
        let mut fields = vec![("chat_id", chat), ("caption", caption)];
        let thread_s;
        if let Some(t) = thread {
            thread_s = t.to_string();
            fields.push(("message_thread_id", &thread_s));
        }
        let body = Self::multipart_body(
            &boundary,
            &fields,
            if is_photo { "photo" } else { "document" },
            &fname,
            &mime,
            &bytes,
        );
        let method = if is_photo { "sendPhoto" } else { "sendDocument" };
        let resp = self
            .client
            .post(self.url(method))
            .header("Content-Type", format!("multipart/form-data; boundary={boundary}"))
            .body(body)
            .send()
            .await?;
        let v: serde_json::Value = resp.json().await?;
        let mid = Self::msg_id(&v)?;
        let fid = v
            .pointer("/result/photo/2/file_id")
            .or_else(|| v.pointer("/result/photo/0/file_id"))
            .or_else(|| v.pointer("/result/document/file_id"))
            .and_then(|f| f.as_str())
            .unwrap_or("")
            .to_string();
        Ok((mid, fid))
    }

    fn msg_id(v: &serde_json::Value) -> Result<i64> {
        v.get("ok")
            .and_then(|o| o.as_bool())
            .filter(|&o| o)
            .ok_or_else(|| anyhow::anyhow!("telegram ok=false: {}", v.to_string().chars().take(200).collect::<String>()))?;
        v.get("result")
            .and_then(|r| r.get("message_id"))
            .and_then(|m| m.as_i64())
            .ok_or_else(|| anyhow::anyhow!("telegram: missing message_id"))
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TgUpdate {
    #[serde(default)]
    pub update_id: i64,
    pub message: Option<TgMessage>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TgReplyTo {
    #[serde(default)]
    pub message_id: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TgMessage {
    #[serde(default)]
    pub message_id: i64,
    #[serde(default)]
    pub reply_to_message: Option<TgReplyTo>,
    #[serde(default)]
    pub chat: TgChat,
    #[serde(default)]
    pub from: Option<TgUser>,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub caption: String,
    pub photo: Option<Vec<TgPhoto>>,
    pub document: Option<TgDoc>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TgChat {
    #[serde(default)]
    pub id: i64,
    #[serde(default)]
    pub message_thread_id: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TgUser {
    #[serde(default)]
    pub id: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TgPhoto {
    #[serde(default)]
    pub file_id: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TgDoc {
    #[serde(default)]
    pub file_id: String,
    #[serde(default)]
    pub file_name: String,
}

/// Split `"<chat>[/<topic>]..."` key into chat id + optional topic.
pub fn split_tg_target(key: &str) -> (String, Option<i64>) {
    if let Some((c, t)) = key.split_once('/') {
        (c.to_string(), t.parse::<i64>().ok())
    } else {
        (key.to_string(), None)
    }
}

/// Bridge runtime: poll Zalo (reuse agent primitives) + Telegram long-poll.
/// Runs until Ctrl-C. `--dry-run` logs without sending either way.
pub async fn run_bridge_loop(
    session: crate::session::Session,
    db_path: String,
    data_dir: PathBuf,
    quota_bytes: u64,
    topic_map: TopicMap,
    owner_id: i64,
    dry_run: bool,
) -> Result<()> {
    run_bridge_loop_inner(session, db_path, data_dir, quota_bytes, topic_map, owner_id, dry_run, false).await
}

/// Full loop with explicit media switch (PR1: text-only default).
#[allow(clippy::too_many_arguments)]
pub async fn run_bridge_loop_full(
    session: crate::session::Session,
    db_path: String,
    data_dir: PathBuf,
    quota_bytes: u64,
    topic_map: TopicMap,
    owner_id: i64,
    dry_run: bool,
    media: bool,
) -> Result<()> {
    run_bridge_loop_inner(session, db_path, data_dir, quota_bytes, topic_map, owner_id, dry_run, media).await
}

#[allow(clippy::too_many_arguments)]
async fn run_bridge_loop_inner(
    session: crate::session::Session,
    db_path: String,
    data_dir: PathBuf,
    quota_bytes: u64,
    topic_map: TopicMap,
    owner_id: i64,
    dry_run: bool,
    media: bool,
) -> Result<()> {
    let token = std::env::var("TELEGRAM_BOT_TOKEN")
        .unwrap_or_default();
    if token.trim().is_empty() && !dry_run {
        anyhow::bail!("thiếu TELEGRAM_BOT_TOKEN (hoặc chạy --dry-run để test không gửi)");
    }
    if !bridge_owner_is_configured(owner_id) {
        anyhow::bail!("--tg-bridge yêu cầu --tg-owner <telegram_user_id> hợp lệ (khác 0)");
    }
    // Reverse map: zalo tid -> tg target.
    let mut rev: HashMap<String, String> = HashMap::new();
    for (tg, zt) in &topic_map {
        rev.insert(zt.clone(), tg.clone());
    }
    let tg = TgClient { base: "https://api.telegram.org".into(), token, client: reqwest::Client::builder().timeout(std::time::Duration::from_secs(60)).build()? };
    let mut threads = crate::chat::load_threads_cache();
    crate::store::load_history_into_threads(&db_path, &mut threads, 50);
    let mut state = crate::chat::PollState::default();
    let mut seen: HashSet<String> = HashSet::new();
    for th in &threads {
        for m in &th.messages {
            seen.insert(m.id.clone());
        }
    }
    let mut tg_offset: i64 = 0;
    // Persist offset in thread KV ("__bridge" pseudo-thread).
    if let Ok(st) = crate::store::MessageStore::open(&db_path) {
        if let Some(v) = st.thread_kv_get("__bridge", "tg_offset") {
            tg_offset = v.parse::<i64>().unwrap_or(0);
        }
    }
    println!("[bridge] start: {} pairs, quota {}MB{}",
        topic_map.len(), quota_bytes / 1024 / 1024, if dry_run { " [dry-run]" } else { "" });
    let mut topic_map = topic_map;
    {
        let guesses: Vec<(String, String)> = topic_map
            .iter()
            .filter(|(k, _)| !k.contains('/'))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (chat, ztid) in guesses {
            let tname = threads.iter().find(|t| t.id == ztid).map(|t| t.name.clone()).unwrap_or_else(|| ztid.clone());
            if dry_run {
                println!("[bridge dry] would ensure topic in {chat} for '{tname}'");
                continue;
            }
            if !tg.is_forum(&chat).await {
                eprintln!("[bridge] chat {chat} is not a forum supergroup — tạo topic thất bại; hãy bật Topics trong group settings hoặc map tới topic có sẵn chat/topic");
                continue;
            }
            let short: String = tname.chars().take(100).collect();
            match tg.create_topic(&chat, &short).await {
                Ok(tid) => {
                    println!("[bridge] created topic {tid} in {chat} for '{tname}'");
                    topic_map.remove(&chat);
                    topic_map.insert(format!("{chat}/{tid}"), ztid);
                }
                Err(e) => eprintln!("[bridge] create topic FAIL {chat}: {e}"),
            }
        }
    }
    loop {
        let mut st = state.clone();
        let mut th = threads.clone();
        if crate::chat::poll_new_messages(&session, &mut st, &mut th).await.is_ok() {
            state = st;
            let before: HashSet<String> = threads
                .iter()
                .flat_map(|t| t.messages.iter().map(|m| m.id.clone()))
                .collect();
            threads = th;
            // Collect one batch, then flush once to preserve order (tgQueue).
            let mut batch: Vec<(String, String, Vec<TgJob>)> = Vec::new();
            for t in threads.clone() {
                let Some(target) = rev.get(&t.id) else { continue };
                for m in t.messages.iter().filter(|m| {
                    !before.contains(&m.id) && !m.id.starts_with("local_") && !m.id.starts_with("tgzalo-")
                }) {
                    seen.insert(m.id.clone());
                    if dry_run {
                        println!("[bridge dry] Z->TG {} :: {}: {}", t.name, m.sender, m.text.chars().take(60).collect::<String>());
                        continue;
                    }
                    if let Ok(mut store) = crate::store::MessageStore::open(&db_path) {
                        match forward_zalo_to_tg(&mut store, &data_dir, quota_bytes, target, &t, m, media).await {
                            Ok(jobs) => {
                                if !jobs.is_empty() {
                                    batch.push((t.id.clone(), m.id.clone(), jobs));
                                }
                            }
                            Err(e) => eprintln!("[bridge] Z->TG build {} FAIL: {e}", m.id),
                        }
                    }
                }
            }
            if !batch.is_empty() {
                let all: Vec<TgJob> = batch.iter().flat_map(|(_, _, js)| js.clone()).collect();
                if dry_run {
                    println!("[bridge dry] flush {} jobs (skipped)", all.len());
                } else {
                    let mids = flush_queue(&tg, all, false).await;
                    // Record echo-guard mappings in send order.
                    if let Ok(mut store) = crate::store::MessageStore::open(&db_path) {
                        let mut k = 0usize;
                        for (tid, mid0, jobs) in &batch {
                            let (chat, _topic) = split_tg_target(rev.get(tid).map(String::as_str).unwrap_or(""));
                            for _ in jobs {
                                if k < mids.len() && mids[k] > 0 {
                                    let _ = store.bridge_sent_put(&format!("{chat}:{}", mids[k]), mid0);
                                    println!("[bridge] Z->TG {mid0} mid={}", mids[k]);
                                }
                                k += 1;
                            }
                        }
                    }
                }
            }
            crate::chat::save_threads_cache(&threads);
        }
        match tg.get_updates(tg_offset, 25).await {
            Ok(updates) => {
                let mut batch_results: Vec<(i64, bool)> = Vec::new();
                let mut processed_seen: Vec<(i64, String)> = Vec::new();
                for u in updates {
                    let update_id = u.update_id;
                    let Some(msg) = u.message else {
                        batch_results.push((update_id, true));
                        continue;
                    };
                    let sender_id = msg.from.as_ref().map(|f| f.id).unwrap_or(0);
                    if !owner_gate_allows(owner_id, sender_id) {
                        batch_results.push((update_id, true));
                        continue;
                    }
                    let key = format!("{}:{}", msg.chat.id, msg.message_id);
                    let already = crate::store::MessageStore::open(&db_path)
                        .ok()
                        .and_then(|st| st.thread_kv_get("__bridge", &format!("tgseen-{key}")))
                        .is_some();
                    if already {
                        batch_results.push((update_id, true));
                        continue;
                    }
                    let full = match msg.chat.message_thread_id {
                        Some(tp) => format!("{}/{}", msg.chat.id, tp),
                        None => msg.chat.id.to_string(),
                    };
                    let ztid = topic_map.get(&full).or_else(|| topic_map.get(&msg.chat.id.to_string()));
                    let Some(ztid) = ztid else {
                        batch_results.push((update_id, true));
                        continue;
                    };
                    let body = if !msg.text.trim().is_empty() { msg.text.clone() } else if !msg.caption.trim().is_empty() { msg.caption.clone() } else { String::new() };
                    let mut media_failed = false;
                    let mut media_sent = false;
                    if media && (msg.photo.is_some() || msg.document.is_some()) && !dry_run {
                        let fid = msg.photo.as_ref().and_then(|p| p.last()).map(|p| p.file_id.clone())
                            .or_else(|| msg.document.as_ref().map(|d| d.file_id.clone()))
                            .unwrap_or_default();
                        let raw_fname = msg.document.as_ref().map(|d| if d.file_name.is_empty() { "file.bin".to_string() } else { d.file_name.clone() }).unwrap_or_else(|| "photo.jpg".to_string());
                        let fname = sanitize_bridge_file_name(&raw_fname);
                        if fid.is_empty() {
                            eprintln!("[bridge] TG->Z file FAIL: thiếu file_id");
                            media_failed = true;
                        } else {
                            match tg.client.get(tg.url("getFile")).query(&[("file_id", fid.as_str())]).send().await {
                                Ok(resp) => match resp.json::<serde_json::Value>().await {
                                    Ok(v) => match v.pointer("/result/file_path").and_then(|p| p.as_str()) {
                                        Some(fp) => {
                                            let durl = format!("https://api.telegram.org/file/bot{}/{}", tg.token, fp);
                                            match tg.client.get(&durl).send().await {
                                                Ok(by) => match crate::media_resources::read_bounded_response(by, BRIDGE_MEDIA_MAX_BYTES).await {
                                                    Ok(bytes) => match crate::store::MessageStore::open(&db_path) {
                                                        Ok(mut store) => {
                                                            let dir = bridge_dir(&data_dir, ztid);
                                                            match std::fs::create_dir_all(&dir) {
                                                                Ok(()) => {
                                                                    let dest = dir.join(format!("tg_{}_{fname}", msg.message_id));
                                                                    match ensure_quota(&mut store, quota_bytes, bytes.len() as u64) {
                                                                        Ok(()) => match std::fs::write(&dest, &bytes) {
                                                                            Ok(()) => {
                                                                                let th = threads.iter().find(|t| &t.id == ztid);
                                                                                let is_group = th.map(|t| t.is_group).unwrap_or(false);
                                                                                let cap = body.clone();
                                                                                match crate::chat::send_attachment(&session, ztid, is_group, &dest, &cap).await {
                                                                                    Ok(_) => {
                                                                                        println!("[bridge] TG->Z file {} ok", msg.message_id);
                                                                                        media_sent = true;
                                                                                    }
                                                                                    Err(e) => {
                                                                                        eprintln!("[bridge] TG->Z file FAIL: {e}");
                                                                                        media_failed = true;
                                                                                    }
                                                                                }
                                                                            }
                                                                            Err(e) => {
                                                                                eprintln!("[bridge] TG->Z file FAIL: {e}");
                                                                                media_failed = true;
                                                                            }
                                                                        },
                                                                        Err(e) => {
                                                                            eprintln!("[bridge] quota refuse: {e}");
                                                                            media_failed = true;
                                                                        }
                                                                    }
                                                                }
                                                                Err(e) => {
                                                                    eprintln!("[bridge] TG->Z file FAIL: {e}");
                                                                    media_failed = true;
                                                                }
                                                            }
                                                        }
                                                        Err(e) => {
                                                            eprintln!("[bridge] TG->Z file FAIL: {e}");
                                                            media_failed = true;
                                                        }
                                                    },
                                                    Err(e) => {
                                                        eprintln!("[bridge] TG->Z file FAIL: {e}");
                                                        media_failed = true;
                                                    }
                                                },
                                                Err(e) => {
                                                    eprintln!("[bridge] TG->Z file FAIL: {e}");
                                                    media_failed = true;
                                                }
                                            }
                                        }
                                        None => {
                                            eprintln!("[bridge] TG->Z file FAIL: thiếu file_path");
                                            media_failed = true;
                                        }
                                    },
                                    Err(e) => {
                                        eprintln!("[bridge] TG->Z file FAIL: {e}");
                                        media_failed = true;
                                    }
                                },
                                Err(e) => {
                                    eprintln!("[bridge] TG->Z file FAIL: {e}");
                                    media_failed = true;
                                }
                            }
                        }
                    }
                    let mut text_failed = false;
                    if !media_sent && !body.trim().is_empty() && !dry_run {
                        let th = threads.iter().find(|t| &t.id == ztid);
                        let is_group = th.map(|t| t.is_group).unwrap_or(false);
                        let res = if is_group {
                            crate::chat::send_group_message(&session, ztid, &body).await
                        } else {
                            crate::chat::send_message(&session, ztid, &body).await
                        };
                        match res {
                            Ok(_) => println!("[bridge] TG->Z text {} ok", msg.message_id),
                            Err(e) => {
                                eprintln!("[bridge] TG->Z text FAIL: {e}");
                                text_failed = true;
                            }
                        }
                    }
                    if dry_run {
                        println!("[bridge dry] TG->Z chat={} topic={:?} :: {}", msg.chat.id, msg.chat.message_thread_id, body.chars().take(80).collect::<String>());
                    }
                    let processed_ok = !media_failed && !text_failed;
                    batch_results.push((update_id, processed_ok));
                    if processed_ok {
                        processed_seen.push((update_id, key));
                    } else {
                        break;
                    }
                }
                let advance = bridge_batch_advance(&batch_results, tg_offset);
                let seen_to_persist: Vec<&(i64, String)> = processed_seen
                    .iter()
                    .filter(|(id, _)| advance.confirmed_update_ids.contains(id))
                    .collect();
                if !seen_to_persist.is_empty() || advance.next_offset != tg_offset {
                    if let Ok(mut store) = crate::store::MessageStore::open(&db_path) {
                        for (_, key) in &seen_to_persist {
                            let _ = store.thread_kv_set("__bridge", &format!("tgseen-{key}"), "1");
                        }
                        let _ = store.thread_kv_set("__bridge", "tg_offset", &advance.next_offset.to_string());
                    }
                    tg_offset = advance.next_offset;
                }
            }
            Err(e) => eprintln!("[bridge] tg poll: {e}"),
        }
        if dry_run {
            eprintln!("[bridge dry] tick ok (tg poll attempted, no sends)");
        }
    }
}

/// Forward one Zalo message to Telegram. Downloads attachments into the
/// buffer dir (quota-checked), uploads, records mapping. Returns TG msg id.
#[allow(clippy::too_many_arguments)]
/// Build outbound job(s) for one Zalo message (no network send here —
/// caller batches jobs and flushes once to preserve order + survive 429).
pub async fn forward_zalo_to_tg(
    store: &mut crate::store::MessageStore,
    data_dir: &std::path::Path,
    quota_bytes: u64,
    tg_target: &str,
    thread: &crate::chat::Thread,
    msg: &crate::chat::ChatMessage,
    media: bool,
) -> Result<Vec<TgJob>> {
    let (chat, topic) = split_tg_target(tg_target);
    let caption = format!("{} · {}", msg.sender, msg.time);
    // Attachment? PR1 is text-only: describe it, skip download.
    let url = msg.link_url.clone().filter(|u| !u.is_empty());
    if url.is_none() || !media {
        let mut text = if msg.text.trim().is_empty() { "(tin nhắn rỗng)".to_string() } else { msg.text.clone() };
        if url.is_some() && !media {
            text.push_str("\n[đính kèm: xem trên Zalo — media ở PR2]");
        }
        // Reply-chain: if this Zalo msg quotes another, map to its TG msg.
        // reply_to_* fields carry original sender/text; resolve via recent mappings is
        // best-effort here (full chain in PR3). Pass None for now.
        // echo-guard + reply-chain mapping filled in after flush (mid known then).
        return Ok(vec![TgJob::Text {
            chat,
            thread: topic,
            text: format!("{caption}\n{text}"),
            reply_to: None,
        }]);
    }
    let url = url.unwrap();
    if !bridge_media_url_allowed(&url) {
        anyhow::bail!("liên kết đính kèm Zalo không an toàn");
    }
    let dir = bridge_dir(data_dir, &thread.id);
    std::fs::create_dir_all(&dir)?;
    let url_path = url.split(['?', '#']).next().unwrap_or("");
    let fname = sanitize_bridge_file_name(url_path);
    let dest = dir.join(format!("{}_{fname}", msg.id.replace('/', "_")));
    let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(120)).build()?;
    let response = client.get(&url).send().await?;
    let bytes = crate::media_resources::read_bounded_response(response, BRIDGE_MEDIA_MAX_BYTES)
        .await
        .map_err(|e| anyhow::anyhow!("không tải được đính kèm Zalo: {e}"))?;
    ensure_quota(store, quota_bytes, bytes.len() as u64)?;
    std::fs::write(&dest, &bytes)?;
    let is_photo = matches!(
        msg.kind,
        crate::message_model::MessageKind::Photo
    ) || dest
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| matches!(e.to_ascii_lowercase().as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp"))
        .unwrap_or(false);
    let label: String = if msg.text.trim().is_empty() { fname.clone() } else { msg.text.chars().take(120).collect() };
    let caption2 = format!("{caption}\n{label}");
    store.bridge_file_put(&BridgeFile {
        msg_id: format!("tgzalo-{}", msg.id),
        thread_id: thread.id.clone(),
        path: dest.to_string_lossy().to_string(),
        tg_file_id: String::new(),
        zalo_url: url,
        bytes: bytes.len() as u64,
        offset: bytes.len() as u64,
        done: true,
        last_access: crate::login::unix_now(),
    })?;
    Ok(vec![TgJob::File {
        chat,
        thread: topic,
        path: dest.to_string_lossy().to_string(),
        caption: caption2,
        is_photo,
    }])
}
