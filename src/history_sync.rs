//! Paged history sync for groups, "Cloud của tôi", and mobile message sync (`Đồng bộ tin nhắn từ điện thoại`, #19, #23, #68).
//!
//! - Group & Cloud history walks `/api/cm/getoldv2` backwards 50 messages at a time from the oldest
//!   message already in `zalo_history.db`, so a second run resumes where the first stopped.
//! - Phone message sync (`sync_phone_messages`, #68) triggers Zalo's mobile pull endpoints
//!   (`/api/message/pull_mobile_msg` cmd `12000` & WebSocket `cmd 590` for Sync V2),
//!   drains `lp_chat` multi-batch queues (`getChatFromPolling`), batch-queries `/api/preloadconvers/get-last-msgs`
//!   across all 1-1 and group threads in 25-thread chunks, and syncs recent cloud/group history into `zalo_history.db`.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Result;
use zeroize::{Zeroize as _, ZeroizeOnDrop, Zeroizing};

use crate::chat::{self, ChatMessage, Sync2QuerySpec, Sync2RequestType, Thread};
use crate::session::Session;
use crate::store::{self, MessageStore, StoredMessage, StoredThread};
pub use crate::sync_proto::{
    decompress_sync_payload, format_sync_v2_call_text, parse_colon_duration_secs,
    try_decompress_sync_payload_owned_with_limit, try_decompress_sync_payload_with_limit,
    MAX_SYNC_PAYLOAD_DECOMPRESSED_BYTES,
};
use crate::sync_proto::{
    backfill_sync2_partition_quotes, decode_sync2_conversation_chunk, decode_sync2_message_chunk,
    is_global_noised_id, normalize_sync2_conversation, parse_partition_conv_id,
    sync2_message_to_stored_message, Sync2ConversationRecord, ZNoiseIdMap,
};
use crate::sync_state::{
    SyncFailureReason, SyncProgressSnapshot, SyncSessionOptions, SyncSessionRegistry,
    SyncSessionStep,
};
use crate::sync_v2_crypto::{
    decrypt_message_cipher, decrypt_metadata_cipher_with_sender, split_sync_v2_frames,
    Sync2SessionRecord, SyncCurveKeyPair,
};

/// Returns `true` when `raw` looks like a colon-formatted call duration (`MM:SS` or `HH:MM:SS`).
pub(crate) fn is_raw_call_duration_text(raw: &str) -> bool {
    parse_colon_duration_secs(raw).is_some()
}

const PAGE: u32 = 50;
/// Pages per thread per run (1 000 messages); run again to go further back.
const MAX_PAGES: usize = 20;
const PAUSE: Duration = Duration::from_millis(400);

/// Set by the GUI's "Dừng" button; checked between pages.
pub static CANCEL: AtomicBool = AtomicBool::new(false);
/// True while a Cloud/Group sync runs, so a second click doesn't start a parallel one.
pub static RUNNING: AtomicBool = AtomicBool::new(false);

/// Set by the GUI's "Dừng đồng bộ điện thoại" button (#68).
pub static PHONE_SYNC_CANCEL: AtomicBool = AtomicBool::new(false);
/// True while a phone message sync (`sync_phone_messages`) is active (#68).
pub static PHONE_SYNC_RUNNING: AtomicBool = AtomicBool::new(false);
/// True when the active phone sync was explicitly triggered by the user (`send_phone_prompt = true`).
pub static PHONE_SYNC_IS_MANUAL: AtomicBool = AtomicBool::new(false);
pub(crate) static PHONE_SYNC_V1_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Opaque token identifying a single active Phone Sync execution for one `account_epoch`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhoneSyncRunToken {
    run_id: u64,
    account_epoch: u64,
}

/// Outcome of [`try_begin_phone_sync`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BeginPhoneSyncOutcome {
    Started(PhoneSyncRunToken),
    Busy { is_manual: bool },
    StaleEpoch,
}

struct PhoneSyncControlState {
    next_run_id: u64,
    active: Option<(u64, u64, bool)>,
}

static PHONE_SYNC_CONTROL: std::sync::Mutex<PhoneSyncControlState> =
    std::sync::Mutex::new(PhoneSyncControlState {
        next_run_id: 1,
        active: None,
    });

/// Atomically acquire Phone Sync ownership for `account_epoch`, syncing `PHONE_SYNC_*` flags.
pub fn try_begin_phone_sync(account_epoch: u64, is_manual: bool) -> BeginPhoneSyncOutcome {
    if crate::account_manager::account_epoch() != account_epoch {
        return BeginPhoneSyncOutcome::StaleEpoch;
    }
    let mut ctrl = PHONE_SYNC_CONTROL
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if crate::account_manager::account_epoch() != account_epoch {
        return BeginPhoneSyncOutcome::StaleEpoch;
    }
    if let Some((_, active_epoch, active_manual)) = ctrl.active {
        if active_epoch == account_epoch {
            return BeginPhoneSyncOutcome::Busy {
                is_manual: active_manual,
            };
        }
    }
    let run_id = ctrl.next_run_id;
    ctrl.next_run_id = ctrl.next_run_id.wrapping_add(1).max(1);
    ctrl.active = Some((run_id, account_epoch, is_manual));
    PHONE_SYNC_IS_MANUAL.store(is_manual, Ordering::SeqCst);
    PHONE_SYNC_CANCEL.store(false, Ordering::SeqCst);
    PHONE_SYNC_RUNNING.store(true, Ordering::SeqCst);
    BeginPhoneSyncOutcome::Started(PhoneSyncRunToken {
        run_id,
        account_epoch,
    })
}

/// Release Phone Sync ownership if `token` is still the active run.
pub fn finish_phone_sync(token: PhoneSyncRunToken) {
    let mut ctrl = PHONE_SYNC_CONTROL
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if ctrl.active.is_some_and(|(active_id, active_epoch, _)| {
        active_id == token.run_id && active_epoch == token.account_epoch
    }) {
        ctrl.active = None;
        PHONE_SYNC_IS_MANUAL.store(false, Ordering::SeqCst);
        PHONE_SYNC_RUNNING.store(false, Ordering::SeqCst);
    }
}

struct PhoneSyncV1Request;

impl Drop for PhoneSyncV1Request {
    fn drop(&mut self) {
        PHONE_SYNC_V1_REQUESTED.store(false, Ordering::Release);
    }
}

/// Persist one thread snapshot on the blocking pool and hand the messages back.
///
/// The caller lends its messages instead of cloning them: the snapshot is consumed
/// here, and the message list is returned even when the write fails.
async fn persist_thread_snapshot(
    db_path: &str,
    snapshot: Thread,
) -> Result<(Result<usize>, Vec<ChatMessage>)> {
    let acc_db = db_path.to_string();
    let (result, messages) = tokio::task::spawn_blocking(move || {
        let result = (|| -> Result<usize> {
            let mut store = MessageStore::open(&acc_db)?;
            store::persist_threads(&mut store, std::slice::from_ref(&snapshot))
        })();
        (result, snapshot.messages)
    })
    .await?;
    Ok((result, messages))
}

/// Fetch older pages for `t` until the server has nothing older, `MAX_PAGES` is hit, or the user
/// cancels. Each page is committed immediately so a crash or cancel loses nothing. SQLite work
/// runs on the blocking pool; no connection is held across an await.
/// Returns how many messages were new to the database.
pub async fn sync_thread(s: &Session, t: &mut Thread) -> Result<usize> {
    let id = t.id.clone();
    let uin = s
        .login
        .as_ref()
        .map(|l| l.uin.as_str())
        .unwrap_or_default()
        .to_string();
    let db_path = store::db_path_for_account(&uin);

    let db_for_load = db_path.clone();
    let id_for_load = id.clone();
    let mut loaded_thread = std::mem::take(t);
    let (loaded_thread, oldest_db) = tokio::task::spawn_blocking(move || {
        let oldest = MessageStore::open(&db_for_load).ok().and_then(|st| {
            let _ = st.hydrate_single_thread(&mut loaded_thread, 1000);
            st.oldest_msg_id(&id_for_load)
        });
        (loaded_thread, oldest)
    })
    .await?;
    *t = loaded_thread;

    let mut added = 0;
    let mut is_old = false;
    let mut cursor = oldest_db.unwrap_or_default();

    if t.messages.is_empty() {
        let resp = match chat::get_cloud_messages(s, &t.id, "0", false, PAGE).await {
            Ok(r) => r,
            Err(e) if chat::is_cloud_stop_retry(&e) => return Ok(0),
            Err(e) => return Err(e),
        };
        let before = t.messages.len();
        chat::merge_group_history(t, &resp);
        if t.messages.len() > before {
            let messages = std::mem::take(&mut t.messages);
            let snapshot = Thread {
                messages,
                ..t.clone()
            };
            let (persisted, messages) = persist_thread_snapshot(&db_path, snapshot).await?;
            t.messages = messages;
            added += persisted?;
        }
        let (has_more, next_is_old, resp_cursor) = chat::parse_cloud_page_meta(&resp);
        if !has_more {
            return Ok(added);
        }
        is_old = next_is_old;
        cursor = require_next_cursor(resp_cursor.or_else(|| next_cursor(t, "")), "")?;
        tokio::time::sleep(PAUSE).await;
    } else if cursor.is_empty() {
        cursor = next_cursor(t, "").unwrap_or_else(|| "0".to_string());
    }

    for _ in 0..MAX_PAGES {
        if CANCEL.load(Ordering::Relaxed) {
            break;
        }
        let resp = match chat::get_cloud_messages(s, &t.id, &cursor, is_old, PAGE).await {
            Ok(r) => r,
            Err(e) if chat::is_cloud_stop_retry(&e) => break,
            Err(e) => return Err(e),
        };
        let (has_more, next_is_old, resp_cursor) = chat::parse_cloud_page_meta(&resp);
        let before = t.messages.len();
        chat::merge_group_history(t, &resp);
        if t.messages.len() > before {
            let messages = std::mem::take(&mut t.messages);
            let snapshot = Thread {
                messages,
                ..t.clone()
            };
            let (persisted, messages) = persist_thread_snapshot(&db_path, snapshot).await?;
            t.messages = messages;
            added += persisted?;
        }
        if t.messages.len() == before && !is_old && next_is_old && has_more {
            // Server signaled cold-storage pagination (`isOld = 1`) for this cursor; retry page once via getoldv2.
            is_old = true;
            tokio::time::sleep(PAUSE).await;
            continue;
        }
        is_old = next_is_old;
        if !has_more {
            break;
        }
        cursor = require_next_cursor(resp_cursor.or_else(|| next_cursor(t, &cursor)), &cursor)?;
        tokio::time::sleep(PAUSE).await;
    }
    Ok(added)
}

fn sync_error_summary(error: &anyhow::Error) -> String {
    if let Some(error) = error.downcast_ref::<crate::session::SessionError>() {
        format!("Zalo trả mã lỗi {}", error.code)
    } else if let Some(error) = error.downcast_ref::<reqwest::Error>() {
        if error.is_timeout() {
            "hết thời gian chờ kết nối".into()
        } else {
            "lỗi kết nối đến Zalo".into()
        }
    } else {
        "lỗi đồng bộ; xem log --dev".into()
    }
}

fn strip_html_tail(input: &str) -> &str {
    let markers: [&[u8]; 5] = [b"<html", b"<!doctype", b"<head", b"<body", b"<!--"];
    let bytes = input.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b != b'<' {
            continue;
        }
        let rest = &bytes[i..];
        if markers
            .iter()
            .any(|m| rest.len() >= m.len() && rest[..m.len()].eq_ignore_ascii_case(m))
        {
            return &input[..i];
        }
    }
    input
}

fn find_http_scheme(input: &str) -> Option<usize> {
    let bytes = input.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b != b'h' && b != b'H' {
            continue;
        }
        let rest = &bytes[i..];
        if (rest.len() >= 8 && rest[..8].eq_ignore_ascii_case(b"https://"))
            || (rest.len() >= 7 && rest[..7].eq_ignore_ascii_case(b"http://"))
        {
            return Some(i);
        }
    }
    None
}

fn strip_url_queries(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = find_http_scheme(rest) {
        out.push_str(&rest[..pos]);
        let after = &rest[pos..];
        let token_end = after
            .char_indices()
            .find(|(_, ch)| ch.is_whitespace())
            .map_or(after.len(), |(idx, _)| idx);
        let token = &after[..token_end];
        if let Some(q_pos) = token.find('?') {
            out.push_str(&token[..q_pos]);
            if let Some(last) = token[q_pos..].chars().last() {
                if matches!(last, ':' | ',' | ';' | ')' | ']' | '.') {
                    out.push(last);
                }
            }
        } else {
            out.push_str(token);
        }
        rest = &after[token_end..];
    }
    out.push_str(rest);
    out
}

/// Sanitize a sync warning or error diagnostic before exposing it in the GUI.
///
/// Strips raw HTML error bodies, URL query parameters, and multi-line whitespace while
/// bounding the output length to 160 characters.
pub fn sanitize_sync_warning(raw: &str) -> String {
    let without_html = strip_html_tail(raw);
    let without_queries = strip_url_queries(without_html);
    let collapsed = without_queries
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let trimmed = collapsed.trim().trim_end_matches(':').trim();
    if trimmed.is_empty() {
        return "Lỗi đồng bộ; xem log --dev".to_string();
    }
    const MAX_WARN_CHARS: usize = 160;
    if trimmed.chars().count() <= MAX_WARN_CHARS {
        trimmed.to_string()
    } else {
        let mut truncated: String = trimmed.chars().take(MAX_WARN_CHARS - 1).collect();
        truncated = truncated
            .trim_end()
            .trim_end_matches(':')
            .trim_end()
            .to_string();
        if truncated.is_empty() {
            return "Lỗi đồng bộ; xem log --dev".to_string();
        }
        truncated.push('…');
        truncated
    }
}

/// Format a Sync V2 fallback or abort diagnostic, appending `" — chuyển sang V1"` only when
/// `switching_to_v1` is `true` while preserving the 160-character warning budget.
pub fn format_v2_fallback_diagnostic(raw: &str, switching_to_v1: bool) -> String {
    let clean = sanitize_sync_warning(raw);
    if !switching_to_v1 {
        return clean;
    }
    const V1_SUFFIX: &str = " — chuyển sang V1";
    if clean.ends_with(V1_SUFFIX) {
        return clean;
    }
    const MAX_WARN_CHARS: usize = 160;
    let suffix_chars = V1_SUFFIX.chars().count();
    if clean.chars().count() + suffix_chars <= MAX_WARN_CHARS {
        return format!("{clean}{V1_SUFFIX}");
    }
    let prefix_cap = MAX_WARN_CHARS.saturating_sub(suffix_chars + 1);
    let mut truncated: String = clean.chars().take(prefix_cap).collect();
    truncated = truncated
        .trim_end()
        .trim_end_matches(':')
        .trim_end()
        .to_string();
    if truncated.is_empty() {
        return format!("Sync V2 không khả dụng{V1_SUFFIX}");
    }
    format!("{truncated}…{V1_SUFFIX}")
}

/// Formats an accurate Vietnamese live-status banner for a `SyncV2Error` notification,
/// returning `None` when the event should be suppressed (e.g., repeated `502` empty-partition
/// notices or `is_last == true` arrivals while a multi-chunk run is still active).
pub fn v2_error_status_note(
    err: i64,
    is_last: bool,
    imported_total: usize,
    sync_running: bool,
    had_prior_502: bool,
    message: &str,
) -> Option<String> {
    if err == 502 {
        if had_prior_502 {
            None
        } else {
            Some(
                "⏳ Điện thoại bỏ qua phân vùng không có dữ liệu (mã 502) — đang tiếp tục đồng bộ…"
                    .to_string(),
            )
        }
    } else if !is_last {
        Some(format!(
            "⏳ Điện thoại bỏ qua 1 phân vùng (mã {err}) — đang tiếp tục nhận các gói tin còn lại…"
        ))
    } else if imported_total > 0 {
        if sync_running {
            None
        } else {
            Some(format!(
                "🎉 Đã giải mã & đồng bộ thành công {imported_total} tin nhắn từ điện thoại vào ứng dụng!"
            ))
        }
    } else {
        Some(format!(
            "⚠️ Lỗi đồng bộ từ điện thoại (mã {err}): {}",
            sanitize_sync_warning(message)
        ))
    }
}

/// Filters `queries` to omit partitions listed in `excluded_partitions`, avoiding redundant
/// Stage 1 retries for partitions whose Stage 0 query returned error-only `502`.
pub fn filter_queries_excluding_partitions(
    queries: &[Sync2QuerySpec],
    excluded_partitions: &std::collections::HashSet<String>,
) -> Vec<Sync2QuerySpec> {
    if excluded_partitions.is_empty() {
        return queries.to_vec();
    }
    queries
        .iter()
        .filter(|q| !excluded_partitions.contains(&q.partition))
        .cloned()
        .collect()
}

/// Collect partitions from a Stage 0 preview `chunk` whose empty `502` outcome is
/// verified by `evidence` and may be skipped in Stage 1.
///
/// Returns an empty set whenever usable data or a non-`502` error was seen, or when
/// indexed `502` receipts do not reliably cover every partition in `chunk`.
pub fn stage0_verified_empty_502_partitions(
    chunk: &[Sync2QuerySpec],
    evidence: &crate::sync_state::Empty502Evidence,
) -> std::collections::HashSet<String> {
    let mut excluded = std::collections::HashSet::new();
    if chunk.is_empty() || evidence.has_usable_data || evidence.saw_non_502_error {
        return excluded;
    }
    let Ok(n) = u32::try_from(chunk.len()) else {
        return excluded;
    };
    let verified_all_empty = if evidence.unindexed_final_502 && evidence.indexed_502_ids.is_empty()
    {
        true
    } else if n == 1 {
        evidence.indexed_502_ids.len() == 1
            && ((evidence.indexed_502_ids.contains(&0) && evidence.total_batches == Some(1))
                || (evidence.indexed_502_ids.contains(&1) && evidence.total_batches == Some(2)))
    } else {
        let covers_zero_based = evidence.indexed_502_ids.len() == chunk.len()
            && evidence.total_batches == Some(n)
            && (0..n).all(|idx| evidence.indexed_502_ids.contains(&idx));
        let covers_one_based = evidence.indexed_502_ids.len() == chunk.len()
            && evidence.total_batches == Some(n.saturating_add(1))
            && (1..=n).all(|idx| evidence.indexed_502_ids.contains(&idx));
        covers_zero_based || covers_one_based
    };
    if verified_all_empty {
        for q in chunk {
            excluded.insert(q.partition.clone());
        }
    }
    excluded
}

/// Classification of a failed Sync V2 conversation discovery page attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoveryPageFailureKind {
    /// Server/startup condition eligible for Sync V1 fallback when no V2 pages succeeded.
    FallbackEligible,
    /// Transient transport/session wait failure (`SocketClosed`, `BatchTimeout`, `ConnectTimeout`, `502`).
    TransientWaitFailure,
    /// Explicit cancellation by user or account switch.
    Cancelled,
    /// User rejected the sync prompt on the mobile device.
    Rejected,
    /// Non-recoverable failure.
    Fatal,
}

/// Recovery action after a Sync V2 conversation discovery page fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoveryPageFailureAction {
    /// Fall back to Sync V1 because no Sync V2 discovery page produced usable results.
    FallbackV1,
    /// Keep completed Sync V2 discovery pages and proceed to target resolution and message sync.
    ContinueWithDiscovered,
    /// Abort Sync V2 discovery without falling back to Sync V1.
    AbortV2,
}

/// Decide whether Sync V2 conversation discovery falls back to V1, continues with already
/// completed pages, or aborts V2 based on `kind` and whether prior pages produced results.
#[must_use]
pub fn decide_discovery_page_failure(
    kind: DiscoveryPageFailureKind,
    has_completed_pages: bool,
) -> DiscoveryPageFailureAction {
    match kind {
        DiscoveryPageFailureKind::Cancelled
        | DiscoveryPageFailureKind::Rejected
        | DiscoveryPageFailureKind::Fatal => DiscoveryPageFailureAction::AbortV2,
        DiscoveryPageFailureKind::FallbackEligible => {
            if has_completed_pages {
                DiscoveryPageFailureAction::ContinueWithDiscovered
            } else {
                DiscoveryPageFailureAction::FallbackV1
            }
        }
        DiscoveryPageFailureKind::TransientWaitFailure => {
            if has_completed_pages {
                DiscoveryPageFailureAction::ContinueWithDiscovered
            } else {
                DiscoveryPageFailureAction::AbortV2
            }
        }
    }
}

/// Maximum reconnect retries for a single Sync V2 conversation discovery page after `SocketClosed`.
pub const MAX_DISCOVERY_PAGE_WS_RETRIES: u8 = 1;
/// Maximum total WebSocket reconnect recoveries across all Sync V2 discovery pages.
pub const MAX_DISCOVERY_TOTAL_WS_RECOVERIES: u8 = 2;

/// Returns `true` while a discovery page may wait for WebSocket reconnect and retry after `SocketClosed`.
#[must_use]
pub fn should_retry_discovery_socket_close(
    page_ws_retries: u8,
    discovery_ws_recoveries: u8,
) -> bool {
    page_ws_retries < MAX_DISCOVERY_PAGE_WS_RETRIES
        && discovery_ws_recoveries < MAX_DISCOVERY_TOTAL_WS_RECOVERIES
}

/// Classify a terminal discovery-page wait failure after any bounded WebSocket reconnect retry is exhausted.
#[must_use]
pub fn classify_discovery_wait_failure(reason: &SyncFailureReason) -> DiscoveryPageFailureKind {
    match reason {
        SyncFailureReason::SocketClosed => DiscoveryPageFailureKind::FallbackEligible,
        SyncFailureReason::BatchTimeout
        | SyncFailureReason::ConnectTimeout
        | SyncFailureReason::ProtocolError(502) => DiscoveryPageFailureKind::TransientWaitFailure,
        SyncFailureReason::UserCancelled => DiscoveryPageFailureKind::Cancelled,
        SyncFailureReason::UserRejected => DiscoveryPageFailureKind::Rejected,
        _ => DiscoveryPageFailureKind::Fatal,
    }
}

/// Returns `true` for numeric server message IDs accepted as `/api/cm/getoldv2` cursors.
/// Local synthetic IDs (`out_*`, `msg_*`, `{thread}_{ts}`) and `"0"` are rejected by the server.
pub fn is_server_msg_id(id: &str) -> bool {
    !id.is_empty() && id != "0" && id.bytes().all(|b| b.is_ascii_digit())
}

/// Scan `messages` (assumed sorted oldest-first) for the oldest valid numeric server message ID.
pub fn oldest_server_msg_id(messages: &[chat::ChatMessage]) -> Option<String> {
    messages
        .iter()
        .map(|m| m.id.as_str())
        .find(|id| is_server_msg_id(id))
        .map(str::to_string)
}

/// Next pagination step after merging one cloud history page (`/api/cm/getrecentv2` or `getoldv2`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloudPageAction {
    /// Retry the same cursor against cold storage (`isOld = 1` / `getoldv2`).
    SwitchToOldStorage,
    /// Advance to `next_cursor` and request the next older page.
    Continue {
        next_cursor: String,
        next_is_old: bool,
    },
    /// Server reported `more_after = true` but did not return a distinct valid cursor.
    /// Treated as a retryable failure so the thread is never permanently locked out.
    Stalled,
    /// Server explicitly reported `more_after = false` (no older history).
    Exhausted,
}

/// Decide the next cloud pagination step from the merged page metadata.
///
/// Unlike a naive `new_len == prev_len` check, a page containing only already-persisted or
/// filtered messages still advances when `more_after` is `true` and the cursor moves to a
/// distinct valid server message ID; the caller bounds total iterations via `MAX_CLOUD_PAGES`.
pub fn next_cloud_page_action(
    cursor: &str,
    is_old: bool,
    prev_len: usize,
    new_len: usize,
    more_after: bool,
    next_is_old: bool,
    next_cursor: Option<String>,
) -> CloudPageAction {
    if new_len == prev_len && !is_old && next_is_old && more_after {
        return CloudPageAction::SwitchToOldStorage;
    }
    if !more_after {
        return CloudPageAction::Exhausted;
    }
    match next_cursor.filter(|nc| is_server_msg_id(nc) && nc != cursor) {
        Some(nc) => CloudPageAction::Continue {
            next_cursor: nc,
            next_is_old,
        },
        None => CloudPageAction::Stalled,
    }
}

/// Compute the SQLite read window for a `LoadGroupHistory` request, respecting any prior
/// window escalation (`min_window`) when earlier clicks hit a full raw window of duplicate rows.
pub fn compute_local_db_window(have: usize, min_window: usize) -> usize {
    have.saturating_add(300).max(min_window).max(500)
}

/// Oldest timestamp (ms) a history load may keep the GUI thread down to, or `None` to keep all.
///
/// A load reads the newest `load_limit` stored rows. Rows the GUI holds below that window
/// need not connect to it: a poll can add a days-old block beside the newest page
/// (`re-notes/02_chat_data.md` §2), and keeping it hid every stored row in between. Only a
/// full, successful read proves older rows are stored, so only then is the thread trimmed;
/// "Tải thêm" reads them back in order. Callers pass `db_read_ok && (is_group || Cloud của tôi)`
/// so plain 1-1 threads, whose rows have no cloud copy, are never trimmed.
pub fn history_window_edge(
    db_read_ok: bool,
    raw_db_rows: usize,
    load_limit: usize,
    delivered: &[chat::ChatMessage],
) -> Option<i64> {
    if !db_read_ok || raw_db_rows < load_limit {
        return None;
    }
    delivered
        .iter()
        .map(|m| crate::clock::normalize_ts_ms(m.ts))
        .filter(|&ts| ts > 0)
        .min()
}

/// Drop rows older than `edge_ts` (from [`history_window_edge`]); rows without a time stay.
pub fn trim_below_window(messages: &mut Vec<chat::ChatMessage>, edge_ts: i64) {
    messages.retain(|m| m.ts <= 0 || crate::clock::normalize_ts_ms(m.ts) >= edge_ts);
}

/// Compute the escalated minimum SQLite window for the next click when a full raw window
/// (`raw_db_rows >= load_limit`) yielded no additional deduplicated messages (`loaded_len <= have`).
/// Returns `None` when the window should reset (more messages were delivered or DB is exhausted).
pub fn next_escalated_db_window(
    load_limit: usize,
    raw_db_rows: usize,
    loaded_len: usize,
    have: usize,
) -> Option<usize> {
    if raw_db_rows >= load_limit && loaded_len <= have {
        Some(load_limit.saturating_add(300))
    } else {
        None
    }
}

/// Final UI notification outcome after a `LoadGroupHistory` request finishes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistoryLoadOutcome {
    /// Delivered `added` older messages to the thread.
    LoadedMore { added: usize },
    /// Transient network or API failure; never lock out the load-more button.
    TransientError,
    /// Group/Cloud history is exhausted both locally and on the server.
    ReachedStart,
    /// User explicitly requested older 1-1 DM history and local SQLite is exhausted.
    DirectChatLocalExhausted,
    /// Silent completion (for example, auto-hydrate on a 1-1 DM with no extra local rows).
    Silent,
}

/// Decide which UI event to emit after a `LoadGroupHistory` run completes.
///
/// Local exhaustion is determined by comparing `raw_db_rows < load_limit` (raw SQLite rows
/// returned before in-memory deduplication) instead of comparing deduped `loaded_len >= COUNT(*)`,
/// which can stay false forever if any near-duplicate pair was merged in RAM.
#[allow(clippy::too_many_arguments)]
pub fn decide_history_load_outcome(
    is_cloud_backed: bool,
    user_initiated: bool,
    have: usize,
    loaded_len: usize,
    raw_db_rows: usize,
    load_limit: usize,
    server_exhausted: bool,
    has_api_error: bool,
) -> HistoryLoadOutcome {
    if loaded_len > have {
        return HistoryLoadOutcome::LoadedMore {
            added: loaded_len - have,
        };
    }
    if has_api_error {
        return HistoryLoadOutcome::TransientError;
    }
    let local_db_exhausted = raw_db_rows < load_limit;
    if is_cloud_backed && server_exhausted && local_db_exhausted {
        return HistoryLoadOutcome::ReachedStart;
    }
    if !is_cloud_backed && user_initiated && local_db_exhausted {
        return HistoryLoadOutcome::DirectChatLocalExhausted;
    }
    HistoryLoadOutcome::Silent
}

/// Returns `true` when selecting a thread should trigger a one-shot hydration from SQLite
/// (and cloud for groups / Cloud của tôi).
///
/// Message count is no evidence of hydration: a poll can leave a thread with dozens of rows
/// around a hole (a stale preview block beside the newest page), and skipping the SQLite read
/// then hid every stored message in between. `already_hydrated` keeps it to once per session.
pub fn should_auto_hydrate_thread(
    switched_thread: bool,
    current_len: usize,
    already_hydrated: bool,
    reached_start: bool,
) -> bool {
    (switched_thread || current_len == 0) && !already_hydrated && !reached_start
}

/// The oldest server message id after a merge, or `None` when the page didn't move the cursor
/// back (the server returned only messages we already had); continuing would loop forever.
/// Local echoes (`out_*`) are not valid cursors, hence the digits-only filter.
fn next_cursor(t: &Thread, current: &str) -> Option<String> {
    oldest_server_msg_id(&t.messages).filter(|oldest| oldest != current)
}

fn require_next_cursor(candidate: Option<String>, current: &str) -> Result<String> {
    candidate
        .filter(|cursor| !cursor.is_empty() && cursor != current)
        .ok_or_else(|| {
            anyhow::anyhow!("server indicated more history but the cursor did not advance")
        })
}

static LATEST_MOBILE_TEMP_KEY: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// Record a fresh `temp_key` received from a `transfer_after_login` control event.
pub fn set_latest_mobile_temp_key(temp_key: &str) {
    if let Ok(mut g) = LATEST_MOBILE_TEMP_KEY.lock() {
        *g = temp_key.trim().to_string();
    }
}

/// Return the most recent `temp_key` issued by the user's phone on login (if any).
pub fn latest_mobile_temp_key() -> String {
    LATEST_MOBILE_TEMP_KEY
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default()
}
static LAST_MOBILE_SYNC_STATUS: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Record the latest status returned by the user's phone (`WaitingConfirmOnPhone`, `MobileBusyRestoring`, etc.).
pub fn set_last_mobile_sync_status(status: Option<String>) {
    if let Ok(mut g) = LAST_MOBILE_SYNC_STATUS.lock() {
        *g = status;
    }
}

static LAST_PHONE_SYNC_ERROR: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn set_last_phone_sync_error(error: Option<String>) {
    if let Ok(mut g) = LAST_PHONE_SYNC_ERROR.lock() {
        *g = error;
    }
}

/// Why the phone (Sync V2) step of the last `sync_phone_messages` run could not start,
/// e.g. no Zalo PC WASM on this machine. `None` when it started or was not attempted.
pub fn last_phone_sync_error() -> Option<String> {
    LAST_PHONE_SYNC_ERROR.lock().ok().and_then(|g| g.clone())
}

/// Read the latest status returned by the user's phone during `sync_phone_messages`.
pub fn last_mobile_sync_status() -> Option<String> {
    LAST_MOBILE_SYNC_STATUS.lock().ok().and_then(|g| g.clone())
}


static CURRENT_SYNC_KEYS: std::sync::Mutex<Option<(rsa::RsaPrivateKey, String)>> =
    std::sync::Mutex::new(None);

/// Retrieve the active RSA 2048 keys used for mobile sync decryption without consuming them.
pub fn get_sync_keys() -> Option<(rsa::RsaPrivateKey, String)> {
    CURRENT_SYNC_KEYS.lock().ok().and_then(|g| g.clone())
}

/// Retrieve the active RSA 2048 public key.
pub fn get_sync_public_key() -> Option<String> {
    CURRENT_SYNC_KEYS.lock().ok().and_then(|g| g.as_ref().map(|(_, pub_k)| pub_k.clone()))
}
/// Clear the active sync keys once sync is finalized.
pub fn clear_sync_keys() {
    if let Ok(mut g) = CURRENT_SYNC_KEYS.lock() {
        *g = None;
    }
}

/// Load (hoặc gen 1 lần + lưu `accounts/<uin>/sync_rsa_identity.json`) RSA-2048 key cố định của
/// tài khoản cho V1 `pullMobileMsg` (`cmd 12000`). Đúng Zalo PC: phone match
/// `pc_name`+`public_key` khi gửi `user_confirm` về — key mới mỗi lần khiến
/// phone thấy thiết bị lạ, bấm vào thông báo không mở được.
pub fn generate_sync_public_key_for(uin: &str) -> String {
    use rsa::pkcs8::{DecodePrivateKey, EncodePrivateKey, EncodePublicKey};
    use rsa::{RsaPrivateKey, RsaPublicKey};
    use base64::Engine;

    let path = crate::account_manager::sync_rsa_path_for(uin);
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(raw) = std::fs::read_to_string(&path) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
            if let Some(pem) = v.get("private_pem").and_then(|x| x.as_str()) {
                if let Ok(priv_key) = RsaPrivateKey::from_pkcs8_pem(pem) {
                    let pub_key = RsaPublicKey::from(&priv_key);
                    if let Ok(der) = pub_key.to_public_key_der() {
                        let b64 = base64::engine::general_purpose::STANDARD.encode(der.as_bytes());
                        if let Ok(mut g) = CURRENT_SYNC_KEYS.lock() {
                            *g = Some((priv_key, b64.clone()));
                        }
                        crate::logger::log_sync("rsa: dùng key đã lưu");
                        return b64;
                    }
                }
            }
        }
    }
    let mut rng = rsa::rand_core::OsRng;
    if let Ok(priv_key) = RsaPrivateKey::new(&mut rng, 2048) {
        let pub_key = RsaPublicKey::from(&priv_key);
        if let Ok(der) = pub_key.to_public_key_der() {
            let b64 = base64::engine::general_purpose::STANDARD.encode(der.as_bytes());
            if let Ok(pem) = priv_key.to_pkcs8_pem(rsa::pkcs8::LineEnding::LF) {
                let doc = serde_json::json!({ "private_pem": pem.as_str() });
                let text = serde_json::to_string_pretty(&doc).unwrap_or_default();
                let _ = crate::data_dir::write_private_atomic(&path, text.as_bytes());
            }
            if let Ok(mut g) = CURRENT_SYNC_KEYS.lock() {
                *g = Some((priv_key, b64.clone()));
            }
            crate::logger::log_sync("rsa: đã gen key mới + lưu");
            return b64;
        }
    }
    String::new()
}

/// Wrapper giữ tương thích chữ ký cũ, tự đọc theo `active_uin()`.
pub fn generate_sync_public_key() -> String {
    let uin = crate::account_manager::active_uin();
    generate_sync_public_key_for(&uin)
}
/// Synchronize 1-1 and group messages from the user's phone and Zalo cloud (`Đồng bộ tin nhắn từ điện thoại`, #68).
///
/// Workflow:
/// 1. Sends mobile pull signal (tries Sync V2 `cmd 590` first for iOS, and automatically falls back
///    to Sync V1 `/api/message/pull_mobile_msg` `cmd 12000` for Android if V2 receives no response).
/// 2. Drains `lp_chat` (`get_chat_from_polling`) across multiple batches to collect queued 1-1 & group messages.
/// 3. Queries `/api/preloadconvers/get-last-msgs` (`get_last_msgs`) in 25-thread batches across all
///    1-1 and group conversations and merges messages into `threads`.
/// 4. Fetches recent & older pages via `/api/cm/getrecentv2` and `/api/cm/getoldv2` for Cloud & groups.
/// 5. Persists all merged messages to per-account SQLite (`accounts/<uin>_history.db`) and cache.
///
/// Returns `(added_messages, synced_threads_count)`.
pub async fn sync_phone_messages<F>(
    s: &Session,
    poll_state: &tokio::sync::Mutex<chat::PollState>,
    threads: &mut Vec<Thread>,
    on_progress: F,
) -> Result<(usize, usize)>
where
    F: FnMut(f32, String),
{
    sync_phone_messages_opts(s, poll_state, threads, true, on_progress).await
}

/// Protocol path used to synchronize phone history during a sync run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PhoneSyncProtocol {
    /// Pure-Rust Sync V2 (WebSocket `cmd 590` + Curve25519/ChaCha20-Poly1305).
    V2,
    /// Legacy Sync V1 (`cmd 12000` + RSA/AES `.db.crypt` container).
    V1,
    /// Only cloud/group history was synchronized (no phone protocol succeeded).
    #[default]
    CloudOnly,
}

/// Detailed result for the GUI so partial fetch failures are not reported as success.
#[derive(Debug, Clone, Default)]
pub struct PhoneSyncReport {
    /// Protocol path that delivered phone history (or `CloudOnly`).
    pub protocol: PhoneSyncProtocol,
    /// Total new messages persisted across phone and cloud phases.
    pub added: usize,
    /// Messages imported from phone batches (V2 or V1).
    pub phone_added: usize,
    /// Messages imported from cloud/group endpoints.
    pub cloud_added: usize,
    /// Number of threads with at least one message after sync.
    pub active_threads: usize,
    /// Number of conversations discovered via Sync V2 conversation discovery.
    pub conversations_discovered: usize,
    /// Typed Sync V2/V1 failure reason, if phone sync terminated abnormally.
    pub failure_reason: Option<SyncFailureReason>,
    /// Human-readable error summary if phone sync failed.
    pub error: Option<String>,
    /// Non-fatal warnings encountered during sync phases.
    pub warnings: Vec<String>,
}

/// Synchronize messages with explicit control over whether to send a wake-up/pull prompt
/// (`send_phone_prompt`) to the user's phone or only drain server/cloud queues.
pub async fn sync_phone_messages_opts<F>(
    s: &Session,
    poll_state: &tokio::sync::Mutex<chat::PollState>,
    threads: &mut Vec<Thread>,
    send_phone_prompt: bool,
    on_progress: F,
) -> Result<(usize, usize)>
where
    F: FnMut(f32, String),
{
    let report =
        sync_phone_messages_with_report(s, poll_state, threads, send_phone_prompt, on_progress)
            .await?;
    Ok((report.added, report.active_threads))
}

/// Maximum pages to walk during Sync V2 conversation discovery (`req.type = "conversation"`).
const MAX_CONV_DISCOVERY_PAGES: usize = 10;
/// Page size for Sync V2 conversation discovery queries.
const CONV_DISCOVERY_PAGE_LIMIT: i64 = 1_000;
/// Preview limit for `priority = 0` (`HIGH`) Sync V2 message queries.
const SYNC_V2_PREVIEW_LIMIT: i64 = 20;
/// Full/incremental message limit for `priority = 1` (`NORMAL`) Sync V2 message queries.
const SYNC_V2_FULL_LIMIT: i64 = 100_000;

enum V2StartOutcome {
    Started {
        sync_id: String,
        progress_rx: tokio::sync::watch::Receiver<SyncProgressSnapshot>,
    },
    InstantFallbackV1 {
        reason: SyncFailureReason,
        diagnostic: String,
    },
    Failed {
        reason: SyncFailureReason,
        diagnostic: String,
    },
}

enum V2SessionWaitOutcome {
    Fulfilled,
    FallbackV1 {
        reason: Option<SyncFailureReason>,
        diagnostic: String,
    },
    Cancelled,
    Rejected,
    Failed {
        reason: SyncFailureReason,
        diagnostic: String,
        empty_502_evidence: crate::sync_state::Empty502Evidence,
    },
}

/// Outcome of dispatching a Sync V2 `cmd 590` request with bounded reconnect/timeout retries.
#[derive(Debug, Clone, PartialEq)]
pub enum Cmd590DispatchResult {
    /// Server acknowledged `cmd 590` on WebSocket connection `conn_id`.
    Acked {
        /// Identifier of the active WebSocket connection that carried `cmd 590`.
        conn_id: u64,
        /// Correlated `cmd 590` server acknowledgement.
        ack: crate::socket::WsSyncAck,
    },
    /// User or account switch cancelled the dispatch before sending or completing.
    Cancelled,
    /// Dispatch failed immediately on server rejection or after exhausting bounded transport/timeout retries.
    Failed(crate::socket::WsSyncAckError),
}

/// Dispatch Sync V2 `cmd 590` with injected readiness, wait, sleep, send, and cancel hooks.
pub async fn dispatch_sync_v2_cmd_590_with<
    FConn,
    FWait,
    WaitFut,
    FSleep,
    SleepFut,
    FSend,
    SendFut,
    FCancel,
>(
    mut is_connected: FConn,
    mut wait_until_connected: FWait,
    mut sleep: FSleep,
    mut send_and_wait: FSend,
    mut is_cancelled: FCancel,
) -> Cmd590DispatchResult
where
    FConn: FnMut() -> bool,
    FWait: FnMut(Duration) -> WaitFut,
    WaitFut: std::future::Future<Output = bool>,
    FSleep: FnMut(Duration) -> SleepFut,
    SleepFut: std::future::Future<Output = ()>,
    FSend: FnMut() -> SendFut,
    SendFut: std::future::Future<
        Output = std::result::Result<
            (u64, crate::socket::WsSyncAck),
            crate::socket::WsSyncAckError,
        >,
    >,
    FCancel: FnMut() -> bool,
{
    let mut ready_to_send = true;
    if !is_connected() {
        crate::logger::log_sync("V2 WS cmd 590 waiting for WebSocket connection...");
        let connected = wait_until_connected(Duration::from_secs(15)).await;
        if is_cancelled() {
            return Cmd590DispatchResult::Cancelled;
        }
        if connected {
            sleep(Duration::from_millis(250)).await;
        } else {
            ready_to_send = false;
        }
    }
    if is_cancelled() {
        return Cmd590DispatchResult::Cancelled;
    }

    let mut ws_res = if ready_to_send {
        send_and_wait().await
    } else {
        Err(crate::socket::WsSyncAckError::NotConnected)
    };
    let mut transport_retries = 0u8;
    let mut timeout_retries = 0u8;
    loop {
        if ws_res.is_ok() {
            break;
        }
        if is_cancelled() {
            return Cmd590DispatchResult::Cancelled;
        }
        match &ws_res {
            Err(
                crate::socket::WsSyncAckError::NotConnected
                | crate::socket::WsSyncAckError::SocketClosed,
            ) if transport_retries < 3 => {
                transport_retries += 1;
                crate::logger::log_sync(&format!(
                    "V2 WS cmd 590 interrupted, waiting for WebSocket reconnect (attempt {transport_retries}/3)..."
                ));
                let connected = wait_until_connected(Duration::from_secs(15)).await;
                if is_cancelled() {
                    return Cmd590DispatchResult::Cancelled;
                }
                if !connected {
                    ws_res = Err(crate::socket::WsSyncAckError::NotConnected);
                    continue;
                }
                sleep(Duration::from_millis(250)).await;
                if is_cancelled() {
                    return Cmd590DispatchResult::Cancelled;
                }
                ws_res = send_and_wait().await;
            }
            Err(crate::socket::WsSyncAckError::Timeout { .. }) if timeout_retries < 1 => {
                timeout_retries += 1;
                crate::logger::log_sync(&format!(
                    "V2 WS cmd 590 ACK timed out, retrying once (attempt {timeout_retries}/1)..."
                ));
                if !is_connected() {
                    let connected = wait_until_connected(Duration::from_secs(15)).await;
                    if is_cancelled() {
                        return Cmd590DispatchResult::Cancelled;
                    }
                    if !connected {
                        transport_retries = transport_retries.saturating_add(1);
                        ws_res = Err(crate::socket::WsSyncAckError::NotConnected);
                        continue;
                    }
                    sleep(Duration::from_millis(250)).await;
                } else {
                    sleep(Duration::from_secs(1)).await;
                }
                if is_cancelled() {
                    return Cmd590DispatchResult::Cancelled;
                }
                ws_res = send_and_wait().await;
            }
            _ => break,
        }
    }

    match ws_res {
        Ok((conn_id, ack)) => Cmd590DispatchResult::Acked { conn_id, ack },
        Err(err) => Cmd590DispatchResult::Failed(err),
    }
}

/// Open a pure-Rust Sync V2 session, register it in [`SyncSessionRegistry`], and dispatch
/// `cmd 590` over WebSocket (retrying across transient reconnects, or signaling instant V1
/// fallback on server error codes `211`/`1034` or persistent WS failure).
async fn start_sync_v2_session_with_queries(
    s: &Session,
    req_type: Sync2RequestType,
    priority: u8,
    queries: &[Sync2QuerySpec],
) -> V2StartOutcome {
    let uin = s
        .login
        .as_ref()
        .map(|l| l.uin.as_str())
        .unwrap_or_default();
    let sync_id = crate::param_cipher::random_base62(32);
    let (ek_pair, keys_err) = match generate_sync_v2_keys_for(uin) {
        Ok(_) => match current_v2_keypairs() {
            Ok((_, ek)) => (Some(ek), None),
            Err(err) => (None, Some(err.to_string())),
        },
        Err(err) => (None, Some(err.to_string())),
    };
    let Some(ek_pair) = ek_pair else {
        let diag = format!(
            "Không sinh được khóa Sync V2: {}",
            keys_err.unwrap_or_else(|| "lỗi không xác định".into())
        );
        crate::logger::log_sync(&format!("V2 keygen FAIL: {diag}"));
        return V2StartOutcome::Failed {
            reason: SyncFailureReason::CryptoError,
            diagnostic: diag,
        };
    };

    let progress_rx = SyncSessionRegistry::global().register_session(
        sync_id.clone(),
        ek_pair,
        SyncSessionOptions::default(),
    );
    set_active_v2_sync_id(Some(sync_id.clone()));
    if req_type == Sync2RequestType::Conversation {
        mark_sync_v2_conv_session(&sync_id);
    }

    let ussidx = chat::next_sync_v2_ussidx();
    let payload = match chat::build_sync_v2_payload_with_options(
        s, &sync_id, req_type, priority, ussidx, queries,
    ) {
        Ok(p) => p,
        Err(err) => {
            SyncSessionRegistry::global().remove_session(&sync_id);
            clear_sync_v2_conv_session(&sync_id);
            set_active_v2_sync_id(None);
            let diag = format!("V2 build payload FAIL: {err}");
            crate::logger::log_sync(&diag);
            return V2StartOutcome::Failed {
                reason: SyncFailureReason::ProtocolError(-1),
                diagnostic: diag,
            };
        }
    };

    let dispatch = dispatch_sync_v2_cmd_590_with(
        crate::socket::is_connected,
        |d| crate::socket::wait_until_connected(d, || PHONE_SYNC_CANCEL.load(Ordering::Relaxed)),
        tokio::time::sleep,
        || crate::socket::send_sync_message_ws_request_and_wait_with_conn(&payload),
        || PHONE_SYNC_CANCEL.load(Ordering::Relaxed),
    )
    .await;

    match dispatch {
        Cmd590DispatchResult::Cancelled => {
            SyncSessionRegistry::global().remove_session(&sync_id);
            clear_sync_v2_conv_session(&sync_id);
            set_active_v2_sync_id(None);
            V2StartOutcome::Failed {
                reason: SyncFailureReason::UserCancelled,
                diagnostic: "Đã hủy đồng bộ tin nhắn từ điện thoại".to_string(),
            }
        }
        Cmd590DispatchResult::Acked { conn_id, ack } if ack.is_ok() => {
            if PHONE_SYNC_CANCEL.load(Ordering::Relaxed) {
                let _ = SyncSessionRegistry::global().with_session_mut(&sync_id, |st| {
                    st.set_ws_conn_id(conn_id);
                    st.mark_cancelled();
                });
                dispose_sync_v2_session(&sync_id, crate::socket::SYNC_DISPOSE_USER_CANCEL).await;
                return V2StartOutcome::Failed {
                    reason: SyncFailureReason::UserCancelled,
                    diagnostic: "Đã hủy đồng bộ tin nhắn từ điện thoại".to_string(),
                };
            }
            let _ = SyncSessionRegistry::global().with_session_mut(&sync_id, |st| {
                st.set_ws_conn_id(conn_id);
                st.mark_requested();
            });
            if !crate::socket::is_conn_active(conn_id) {
                let _ = SyncSessionRegistry::global().with_session_mut(&sync_id, |st| {
                    st.mark_failed(SyncFailureReason::SocketClosed);
                });
            }
            crate::logger::log_sync(&format!(
                "V2 WS cmd 590 ACK ok: sync={} type={} prio={} queries={}",
                sync_id.chars().take(8).collect::<String>(),
                req_type.as_str(),
                priority,
                queries.len()
            ));
            V2StartOutcome::Started {
                sync_id,
                progress_rx,
            }
        }
        Cmd590DispatchResult::Acked { ack, .. } if ack.is_v1_fallback_error() => {
            if PHONE_SYNC_CANCEL.load(Ordering::Relaxed) {
                SyncSessionRegistry::global().remove_session(&sync_id);
                clear_sync_v2_conv_session(&sync_id);
                set_active_v2_sync_id(None);
                return V2StartOutcome::Failed {
                    reason: SyncFailureReason::UserCancelled,
                    diagnostic: "Đã hủy đồng bộ tin nhắn từ điện thoại".to_string(),
                };
            }
            let code = ack.error_code.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
            let diag = format!("Sync V2 không khả dụng (mã {code}: {})", ack.error_message);
            crate::logger::log_sync(&diag);
            let _ = SyncSessionRegistry::global().with_session_mut(&sync_id, |st| {
                st.mark_fallback_v1(Some(SyncFailureReason::ProtocolError(code)));
            });
            SyncSessionRegistry::global().remove_session(&sync_id);
            clear_sync_v2_conv_session(&sync_id);
            set_active_v2_sync_id(None);
            V2StartOutcome::InstantFallbackV1 {
                reason: SyncFailureReason::ProtocolError(code),
                diagnostic: diag,
            }
        }
        Cmd590DispatchResult::Acked { ack, .. } => {
            if PHONE_SYNC_CANCEL.load(Ordering::Relaxed) {
                SyncSessionRegistry::global().remove_session(&sync_id);
                clear_sync_v2_conv_session(&sync_id);
                set_active_v2_sync_id(None);
                return V2StartOutcome::Failed {
                    reason: SyncFailureReason::UserCancelled,
                    diagnostic: "Đã hủy đồng bộ tin nhắn từ điện thoại".to_string(),
                };
            }
            let code = ack.error_code.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
            let diag = format!(
                "Sync V2 WS cmd 590 bị từ chối (mã {code}): {}",
                ack.error_message
            );
            crate::logger::log_sync(&diag);
            let _ = SyncSessionRegistry::global().with_session_mut(&sync_id, |st| {
                st.mark_failed(SyncFailureReason::ProtocolError(code));
            });
            SyncSessionRegistry::global().remove_session(&sync_id);
            clear_sync_v2_conv_session(&sync_id);
            set_active_v2_sync_id(None);
            V2StartOutcome::Failed {
                reason: SyncFailureReason::ProtocolError(code),
                diagnostic: diag,
            }
        }
        Cmd590DispatchResult::Failed(crate::socket::WsSyncAckError::ServerError {
            error_code,
            error_message,
            ..
        }) => {
            let code = error_code.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
            let diag = format!("Sync V2 WS cmd 590 lỗi {code}: {error_message}");
            crate::logger::log_sync(&diag);
            SyncSessionRegistry::global().remove_session(&sync_id);
            clear_sync_v2_conv_session(&sync_id);
            set_active_v2_sync_id(None);
            if error_code == 211 || error_code == 1034 {
                V2StartOutcome::InstantFallbackV1 {
                    reason: SyncFailureReason::ProtocolError(code),
                    diagnostic: diag,
                }
            } else {
                V2StartOutcome::Failed {
                    reason: SyncFailureReason::ProtocolError(code),
                    diagnostic: diag,
                }
            }
        }
        Cmd590DispatchResult::Failed(ws_err) => {
            crate::logger::log_sync(&format!(
                "V2 WS cmd 590 failed after reconnect retries: {ws_err}"
            ));
            SyncSessionRegistry::global().remove_session(&sync_id);
            clear_sync_v2_conv_session(&sync_id);
            set_active_v2_sync_id(None);
            let (reason, diagnostic) = match ws_err {
                crate::socket::WsSyncAckError::Timeout { .. } => (
                    SyncFailureReason::ConnectTimeout,
                    "Không nhận được phản hồi Sync V2 qua WebSocket (cmd 590 hết thời gian chờ)"
                        .to_string(),
                ),
                crate::socket::WsSyncAckError::NotConnected
                | crate::socket::WsSyncAckError::SocketClosed
                | crate::socket::WsSyncAckError::ServerError { .. } => (
                    SyncFailureReason::SocketClosed,
                    "Không gửi được yêu cầu Sync V2 qua WebSocket sau khi thử kết nối lại"
                        .to_string(),
                ),
            };
            V2StartOutcome::InstantFallbackV1 { reason, diagnostic }
        }
    }
}

/// Dispose a Sync V2 session over WS `cmd 591` and remove it from both the typed registry
/// and legacy compatibility maps.
async fn dispose_sync_v2_session(sync_id: &str, reason: u8) {
    let _ = SyncSessionRegistry::global().remove_session(sync_id);
    remove_sync_v2_session(sync_id);
    clear_sync_v2_conv_session(sync_id);
    if active_v2_sync_id().as_deref() == Some(sync_id) {
        set_active_v2_sync_id(None);
    }
    if mark_stale_sync_v2_disposed(sync_id) {
        let _ = crate::socket::send_sync_ack_delete_and_wait(sync_id, reason).await;
    }
}

/// Wait for a Sync V2 session to reach a terminal state via [`SyncSessionRegistry`] progress
/// snapshots and timeout checks, reporting Vietnamese progress updates along the way.
async fn await_sync_v2_session<F>(
    sync_id: &str,
    mut progress_rx: tokio::sync::watch::Receiver<SyncProgressSnapshot>,
    base_progress: f32,
    progress_span: f32,
    on_progress: &mut F,
) -> V2SessionWaitOutcome
where
    F: FnMut(f32, String),
{
    let mut last_step = SyncSessionStep::Idle;
    let mut last_idle = false;
    let mut last_batches = 0u32;

    loop {
        if PHONE_SYNC_CANCEL.load(Ordering::Relaxed) {
            let _ = SyncSessionRegistry::global()
                .with_session_mut(sync_id, |st| st.mark_cancelled());
            dispose_sync_v2_session(sync_id, crate::socket::SYNC_DISPOSE_USER_CANCEL).await;
            return V2SessionWaitOutcome::Cancelled;
        }

        let _ = SyncSessionRegistry::global().check_timeouts();
        let snap = progress_rx.borrow().clone();

        if snap.step != last_step
            || snap.mobile_idle != last_idle
            || snap.received_batches != last_batches
        {
            last_step = snap.step.clone();
            last_idle = snap.mobile_idle;
            last_batches = snap.received_batches;
            if snap.mobile_idle {
                on_progress(
                    base_progress + progress_span * 0.4,
                    "📱 Zalo trên điện thoại đang tạm nghỉ — hãy mở lại màn hình Zalo trên điện thoại…".to_string(),
                );
            } else {
                match &snap.step {
                    SyncSessionStep::WaitingConfirm => {
                        on_progress(
                            base_progress + progress_span * 0.15,
                            "📲 Đang chờ bạn bấm 'Đồng bộ' trên màn hình Zalo điện thoại…".to_string(),
                        );
                    }
                    SyncSessionStep::Preparing => {
                        on_progress(
                            base_progress + progress_span * 0.35,
                            "📲 Điện thoại đã xác nhận — đang chuẩn bị gói tin nhắn…".to_string(),
                        );
                    }
                    SyncSessionStep::ReceivingBackup => {
                        let frac = if let Some(total) = snap.total_batches.filter(|&t| t > 0) {
                            (snap.received_batches as f32 / total as f32).clamp(0.0, 1.0)
                        } else {
                            0.6
                        };
                        on_progress(
                            base_progress + progress_span * (0.4 + 0.55 * frac),
                            format!(
                                "📥 Đang nhận và giải mã gói tin nhắn từ điện thoại ({} gói, {} tin)…",
                                snap.received_batches, snap.imported_messages
                            ),
                        );
                    }
                    _ => {}
                }
            }
        }

        match snap.step {
            SyncSessionStep::Fulfilled => {
                for _ in 0..240 {
                    if sync_v2_inflight_count() == 0
                        || PHONE_SYNC_CANCEL.load(Ordering::Relaxed)
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
                if PHONE_SYNC_CANCEL.load(Ordering::Relaxed) {
                    dispose_sync_v2_session(sync_id, crate::socket::SYNC_DISPOSE_USER_CANCEL).await;
                    return V2SessionWaitOutcome::Cancelled;
                }
                match SyncSessionRegistry::global().snapshot(sync_id) {
                    None => {
                        return V2SessionWaitOutcome::Cancelled;
                    }
                    Some(latest) => {
                        if let SyncSessionStep::Failed(reason) = latest.step {
                            let evidence = SyncSessionRegistry::global()
                                .with_session(
                                    sync_id,
                                    crate::sync_state::SyncV2SessionState::empty_502_evidence,
                                )
                                .unwrap_or_default();
                            let diag = format_sync_failure_reason(&reason);
                            dispose_sync_v2_session(sync_id, crate::socket::SYNC_DISPOSE_ERROR)
                                .await;
                            return V2SessionWaitOutcome::Failed {
                                reason,
                                diagnostic: diag,
                                empty_502_evidence: evidence,
                            };
                        }
                    }
                }
                dispose_sync_v2_session(sync_id, crate::socket::SYNC_DISPOSE_SUCCESS).await;
                return V2SessionWaitOutcome::Fulfilled;
            }
            SyncSessionStep::FallbackV1 => {
                let diag = format!(
                    "Sync V2 dừng theo phản hồi máy chủ ({:?})",
                    snap.failure_reason
                );
                dispose_sync_v2_session(sync_id, crate::socket::SYNC_DISPOSE_OUTDATED).await;
                return V2SessionWaitOutcome::FallbackV1 {
                    reason: snap.failure_reason,
                    diagnostic: diag,
                };
            }
            SyncSessionStep::Cancelled => {
                dispose_sync_v2_session(sync_id, crate::socket::SYNC_DISPOSE_USER_CANCEL).await;
                return V2SessionWaitOutcome::Cancelled;
            }
            SyncSessionStep::Rejected => {
                dispose_sync_v2_session(sync_id, crate::socket::SYNC_DISPOSE_USER_CANCEL).await;
                return V2SessionWaitOutcome::Rejected;
            }
            SyncSessionStep::Failed(reason) => {
                let confirmed = SyncSessionRegistry::global().any_confirmed_in_user_session();
                if reason == SyncFailureReason::ConnectTimeout && !confirmed {
                    let diag = "Sync V2 hết thời gian chờ kết nối ban đầu (10s)".to_string();
                    dispose_sync_v2_session(sync_id, crate::socket::SYNC_DISPOSE_OUTDATED).await;
                    return V2SessionWaitOutcome::FallbackV1 {
                        reason: Some(reason),
                        diagnostic: diag,
                    };
                }
                let evidence = SyncSessionRegistry::global()
                    .with_session(
                        sync_id,
                        crate::sync_state::SyncV2SessionState::empty_502_evidence,
                    )
                    .unwrap_or_default();
                let diag = format_sync_failure_reason(&reason);
                dispose_sync_v2_session(sync_id, crate::socket::SYNC_DISPOSE_ERROR).await;
                return V2SessionWaitOutcome::Failed {
                    reason,
                    diagnostic: diag,
                    empty_502_evidence: evidence,
                };
            }
            SyncSessionStep::Released => {
                return V2SessionWaitOutcome::Cancelled;
            }
            SyncSessionStep::Idle
            | SyncSessionStep::Requested
            | SyncSessionStep::WaitingConfirm
            | SyncSessionStep::Preparing
            | SyncSessionStep::ReceivingBackup => {}
        }

        let _ = tokio::time::timeout(Duration::from_millis(250), progress_rx.changed()).await;
    }
}

/// Format a typed [`SyncFailureReason`] into a user-facing Vietnamese diagnostic message.
pub fn format_sync_failure_reason(reason: &SyncFailureReason) -> String {
    match reason {
        SyncFailureReason::ConnectTimeout => {
            "⚠️ Hết thời gian chờ kết nối đồng bộ trên điện thoại".to_string()
        }
        SyncFailureReason::BatchTimeout => {
            "⚠️ Hết thời gian chờ gói tin nhắn từ điện thoại (hãy giữ Zalo trên điện thoại mở)"
                .to_string()
        }
        SyncFailureReason::WakeupTimeout => {
            "⚠️ Điện thoại không phản hồi sau yêu cầu đánh thức".to_string()
        }
        SyncFailureReason::SessionRecordTimeout => {
            "⚠️ Điện thoại không gửi gói khóa phiên (metadata) trong 60 giây".to_string()
        }
        SyncFailureReason::UserRejected => {
            "⚠️ Bạn đã từ chối yêu cầu đồng bộ tin nhắn trên điện thoại".to_string()
        }
        SyncFailureReason::UserCancelled => {
            "Đã hủy đồng bộ tin nhắn từ điện thoại".to_string()
        }
        SyncFailureReason::MobileBusy => {
            "⚠️ Điện thoại đang bận sao lưu/đồng bộ phiên khác".to_string()
        }
        SyncFailureReason::MobileLowStorage => {
            "⚠️ Điện thoại không đủ dung lượng trống để đóng gói tin nhắn".to_string()
        }
        SyncFailureReason::MobileLogout => {
            "⚠️ Zalo trên điện thoại đã đăng xuất trong khi đồng bộ".to_string()
        }
        SyncFailureReason::SocketClosed => {
            "⚠️ Kết nối WebSocket bị gián đoạn khi đang đồng bộ".to_string()
        }
        SyncFailureReason::ProtocolError(code) => {
            format!("⚠️ Lỗi giao thức đồng bộ từ điện thoại (mã {code})")
        }
        SyncFailureReason::CryptoError => {
            "⚠️ Lỗi giải mã dữ liệu đồng bộ Sync V2".to_string()
        }
    }
}

/// Resolved Sync V2 partition target for incremental/preview message sync.
struct SyncV2PartitionTarget {
    partition: String,
    thread_id: String,
    remote_last_ts: i64,
}

/// Resolve raw discovered conversation IDs via `resolve_znoise_ids` (`12390`) and
/// `decrypt_global_noise_ids` (`12054`, up to 2 retries), updating the global [`ZNoiseIdMap`]
/// and dropping unresolved base32 IDs (`GV-065`).
async fn resolve_discovered_conversations(
    s: &Session,
    raw_convs: &[Sync2ConversationRecord],
) -> Vec<SyncV2PartitionTarget> {
    let mut fids = Vec::new();
    let mut gids = Vec::new();
    let mut global_uids = Vec::new();

    for rec in raw_convs {
        let raw = rec.conv_id.trim();
        if raw.is_empty() {
            continue;
        }
        let is_group = rec.conv_type == 2 || raw.starts_with("group_") || raw.starts_with('g');
        let bare = raw
            .strip_prefix("group_")
            .or_else(|| raw.strip_prefix('g'))
            .unwrap_or(raw);
        if is_global_noised_id(bare) {
            if !global_uids.iter().any(|x| x == bare) {
                global_uids.push(bare.to_string());
            }
        } else if bare.bytes().all(|b| b.is_ascii_digit()) {
            if is_group {
                if !gids.iter().any(|x| x == bare) {
                    gids.push(bare.to_string());
                }
            } else if !fids.iter().any(|x| x == bare) {
                fids.push(bare.to_string());
            }
        }
    }

    let mut noise_map = snapshot_sync_v2_noise_map();
    if !fids.is_empty() || !gids.is_empty() {
        if let Ok(resolved) = chat::resolve_znoise_ids(s, &fids, &gids).await {
            for (local, global) in &resolved.local_to_global {
                noise_map.insert_pair(local, global);
            }
        }
    }

    let mut unresolved_globals: Vec<String> = global_uids
        .into_iter()
        .filter(|g| noise_map.resolve_to_local(g) == g.as_str())
        .collect();
    for attempt in 0..2 {
        if unresolved_globals.is_empty() {
            break;
        }
        let (decoded, err) = chat::decrypt_global_noise_ids_partial(s, &unresolved_globals).await;
        for (global, local) in decoded {
            noise_map.insert_pair(&local, &global);
        }
        unresolved_globals.retain(|g| noise_map.resolve_to_local(g) == g.as_str());
        if let Some(err) = err {
            crate::logger::log_sync(&format!(
                "decrypt_global_noise_ids attempt {} failed (remaining={}): {err}",
                attempt + 1,
                unresolved_globals.len()
            ));
        }
    }

    merge_sync_v2_noise_map(&noise_map);

    let mut targets = Vec::new();
    let mut seen_threads = std::collections::HashSet::new();
    for rec in raw_convs {
        let Some(norm) = normalize_sync2_conversation(rec, &noise_map) else {
            continue;
        };
        if !seen_threads.insert(norm.thread_id.clone()) {
            continue;
        }
        let trimmed_conv = rec.conv_id.trim();
        let raw_bare = trimmed_conv
            .strip_prefix("group_")
            .or_else(|| trimmed_conv.strip_prefix('g'))
            .unwrap_or(trimmed_conv);
        let partition = if norm.is_group {
            format!("group/{raw_bare}")
        } else {
            format!("oneone/{raw_bare}")
        };
        targets.push(SyncV2PartitionTarget {
            partition,
            thread_id: norm.thread_id,
            remote_last_ts: i64::try_from(norm.last_ts).unwrap_or(0),
        });
    }
    targets
}

/// Synchronize messages and retain non-fatal endpoint failures for the completion event.
///
/// # Errors
/// Returns an error when there is no active login or required local persistence fails.
pub(crate) async fn sync_phone_messages_with_report<F>(
    s: &Session,
    poll_state: &tokio::sync::Mutex<chat::PollState>,
    threads: &mut Vec<Thread>,
    send_phone_prompt: bool,
    mut on_progress: F,
) -> Result<PhoneSyncReport>
where
    F: FnMut(f32, String),
{
    if s.login.is_none() {
        anyhow::bail!("chưa đăng nhập");
    }
    let uin = s
        .login
        .as_ref()
        .map(|l| l.uin.as_str())
        .unwrap_or_default()
        .to_string();
    let pub_key = generate_sync_public_key_for(&uin);
    let mut warnings = Vec::new();
    let mut protocol = PhoneSyncProtocol::CloudOnly;
    let mut conversations_discovered = 0usize;
    let mut failure_reason: Option<SyncFailureReason> = None;
    let mut phone_error_summary: Option<String> = None;

    if send_phone_prompt {
        set_last_mobile_sync_status(None);
        set_last_phone_sync_error(None);
        reset_sync_v2_imported_count();
        chat::reset_sync_v2_ussidx();
        SyncSessionRegistry::global().reset_for_account_switch();

        on_progress(
            0.08,
            "📲 Đang gửi yêu cầu đồng bộ Sync V2 tới Zalo trên điện thoại (hãy mở Zalo và bấm 'Đồng bộ ngay')…".to_string(),
        );

        let mut should_fallback_v1 = false;
        let mut v2_aborted = false;
        let mut discovered_raw: Vec<Sync2ConversationRecord> = Vec::new();
        let mut current_to = chat::SYNC2_MAX_TS_RANGE_END;

        let mut discovery_ws_recoveries = 0u8;

        'discovery: for page_idx in 0..MAX_CONV_DISCOVERY_PAGES {
            let mut page_ws_retries = 0u8;
            loop {
                if PHONE_SYNC_CANCEL.load(Ordering::Relaxed) {
                    v2_aborted = true;
                    failure_reason = Some(SyncFailureReason::UserCancelled);
                    break 'discovery;
                }
                let conv_query = [Sync2QuerySpec {
                    partition: String::new(),
                    from: 0,
                    to: current_to,
                    limit: CONV_DISCOVERY_PAGE_LIMIT,
                }];
                match start_sync_v2_session_with_queries(
                    s,
                    Sync2RequestType::Conversation,
                    chat::SYNC2_PRIORITY_HIGH,
                    &conv_query,
                )
                .await
                {
                    V2StartOutcome::Started {
                        sync_id,
                        progress_rx,
                    } => {
                        let wait = await_sync_v2_session(
                            &sync_id,
                            progress_rx,
                            0.10 + (page_idx as f32) * 0.01,
                            0.08,
                            &mut on_progress,
                        )
                        .await;
                        let page_convs = take_discovered_conversations(&sync_id);
                        match wait {
                            V2SessionWaitOutcome::Fulfilled => {
                                protocol = PhoneSyncProtocol::V2;
                                let page_len = page_convs.len();
                                let min_ts = page_convs
                                    .iter()
                                    .map(|c| c.last_ts)
                                    .filter(|&ts| ts > 0)
                                    .min()
                                    .and_then(|ts| i64::try_from(ts).ok());
                                discovered_raw.extend(page_convs);
                                if page_len < CONV_DISCOVERY_PAGE_LIMIT as usize {
                                    break 'discovery;
                                }
                                let Some(min_ts) = min_ts else {
                                    break 'discovery;
                                };
                                let next_to = if min_ts >= current_to {
                                    current_to.saturating_sub(1)
                                } else {
                                    min_ts
                                };
                                if next_to <= 0 {
                                    break 'discovery;
                                }
                                current_to = next_to;
                                break;
                            }
                            V2SessionWaitOutcome::FallbackV1 { reason, diagnostic } => {
                                match decide_discovery_page_failure(
                                    DiscoveryPageFailureKind::FallbackEligible,
                                    !discovered_raw.is_empty(),
                                ) {
                                    DiscoveryPageFailureAction::FallbackV1 => {
                                        let clean_diag =
                                            format_v2_fallback_diagnostic(&diagnostic, true);
                                        failure_reason = reason;
                                        phone_error_summary = Some(clean_diag.clone());
                                        set_last_phone_sync_error(Some(clean_diag.clone()));
                                        warnings.push(clean_diag);
                                        should_fallback_v1 = true;
                                    }
                                    DiscoveryPageFailureAction::ContinueWithDiscovered => {
                                        warnings.push(format_v2_fallback_diagnostic(
                                            &diagnostic,
                                            false,
                                        ));
                                    }
                                    DiscoveryPageFailureAction::AbortV2 => {
                                        let clean_diag =
                                            format_v2_fallback_diagnostic(&diagnostic, false);
                                        failure_reason = reason;
                                        phone_error_summary = Some(clean_diag.clone());
                                        set_last_phone_sync_error(Some(clean_diag.clone()));
                                        warnings.push(clean_diag);
                                        v2_aborted = true;
                                    }
                                }
                                break 'discovery;
                            }
                            V2SessionWaitOutcome::Cancelled => {
                                failure_reason = Some(SyncFailureReason::UserCancelled);
                                v2_aborted = true;
                                break 'discovery;
                            }
                            V2SessionWaitOutcome::Rejected => {
                                let diag =
                                    format_sync_failure_reason(&SyncFailureReason::UserRejected);
                                failure_reason = Some(SyncFailureReason::UserRejected);
                                phone_error_summary = Some(diag.clone());
                                set_last_phone_sync_error(Some(diag.clone()));
                                on_progress(1.0, diag);
                                v2_aborted = true;
                                break 'discovery;
                            }
                            V2SessionWaitOutcome::Failed {
                                reason, diagnostic, ..
                            } => {
                                if reason == SyncFailureReason::SocketClosed
                                    && should_retry_discovery_socket_close(
                                        page_ws_retries,
                                        discovery_ws_recoveries,
                                    )
                                {
                                    page_ws_retries += 1;
                                    discovery_ws_recoveries += 1;
                                    crate::logger::log_sync(&format!(
                                        "V2 discovery page {} lost WebSocket after ACK, waiting for reconnect (recovery {}/{MAX_DISCOVERY_TOTAL_WS_RECOVERIES})...",
                                        page_idx + 1,
                                        discovery_ws_recoveries
                                    ));
                                    on_progress(
                                        0.10 + (page_idx as f32) * 0.01,
                                        "🔄 Kết nối WebSocket tạm ngắt — đang kết nối lại để tiếp tục tìm hội thoại…".to_string(),
                                    );
                                    let connected = crate::socket::wait_until_connected(
                                        Duration::from_secs(15),
                                        || PHONE_SYNC_CANCEL.load(Ordering::Relaxed),
                                    )
                                    .await;
                                    if PHONE_SYNC_CANCEL.load(Ordering::Relaxed) {
                                        failure_reason = Some(SyncFailureReason::UserCancelled);
                                        v2_aborted = true;
                                        break 'discovery;
                                    }
                                    if connected {
                                        tokio::time::sleep(Duration::from_millis(250)).await;
                                        continue;
                                    }
                                }
                                let kind = classify_discovery_wait_failure(&reason);
                                match decide_discovery_page_failure(
                                    kind,
                                    !discovered_raw.is_empty(),
                                ) {
                                    DiscoveryPageFailureAction::ContinueWithDiscovered => {
                                        warnings.push(format_v2_fallback_diagnostic(
                                            &diagnostic,
                                            false,
                                        ));
                                    }
                                    DiscoveryPageFailureAction::FallbackV1 => {
                                        let clean_diag =
                                            format_v2_fallback_diagnostic(&diagnostic, true);
                                        failure_reason = Some(reason);
                                        phone_error_summary = Some(clean_diag.clone());
                                        set_last_phone_sync_error(Some(clean_diag.clone()));
                                        warnings.push(clean_diag);
                                        should_fallback_v1 = true;
                                    }
                                    DiscoveryPageFailureAction::AbortV2 => {
                                        let clean_diag =
                                            format_v2_fallback_diagnostic(&diagnostic, false);
                                        failure_reason = Some(reason);
                                        phone_error_summary = Some(clean_diag.clone());
                                        set_last_phone_sync_error(Some(clean_diag.clone()));
                                        on_progress(1.0, clean_diag);
                                        v2_aborted = true;
                                    }
                                }
                                break 'discovery;
                            }
                        }
                    }
                    V2StartOutcome::InstantFallbackV1 { reason, diagnostic } => {
                        match decide_discovery_page_failure(
                            DiscoveryPageFailureKind::FallbackEligible,
                            !discovered_raw.is_empty(),
                        ) {
                            DiscoveryPageFailureAction::FallbackV1 => {
                                let clean_diag = format_v2_fallback_diagnostic(&diagnostic, true);
                                failure_reason = Some(reason);
                                phone_error_summary = Some(clean_diag.clone());
                                set_last_phone_sync_error(Some(clean_diag.clone()));
                                warnings.push(clean_diag);
                                should_fallback_v1 = true;
                            }
                            DiscoveryPageFailureAction::ContinueWithDiscovered => {
                                warnings.push(format_v2_fallback_diagnostic(&diagnostic, false));
                            }
                            DiscoveryPageFailureAction::AbortV2 => {
                                let clean_diag =
                                    format_v2_fallback_diagnostic(&diagnostic, false);
                                failure_reason = Some(reason);
                                phone_error_summary = Some(clean_diag.clone());
                                set_last_phone_sync_error(Some(clean_diag.clone()));
                                warnings.push(clean_diag);
                                v2_aborted = true;
                            }
                        }
                        break 'discovery;
                    }
                    V2StartOutcome::Failed { reason, diagnostic } => {
                        let clean_diag = sanitize_sync_warning(&diagnostic);
                        failure_reason = Some(reason);
                        phone_error_summary = Some(clean_diag.clone());
                        set_last_phone_sync_error(Some(clean_diag.clone()));
                        warnings.push(clean_diag);
                        v2_aborted = true;
                        break 'discovery;
                    }
                }
            }
        }

        if !should_fallback_v1 && !v2_aborted {
            let mut targets = resolve_discovered_conversations(s, &discovered_raw).await;
            conversations_discovered = targets.len();

            let known_partitions = chat::resolve_thread_partitions(s, threads).await;
            for part in known_partitions {
                let (tid, _) = map_sync_v2_partition_id(&part);
                if !targets.iter().any(|t| t.partition == part || t.thread_id == tid) {
                    targets.push(SyncV2PartitionTarget {
                        partition: part,
                        thread_id: tid,
                        remote_last_ts: chat::SYNC2_MAX_TS_RANGE_END,
                    });
                }
            }

            let db_for_bounds = store::db_path_for_account(&uin);
            let local_bounds = tokio::task::spawn_blocking(move || {
                MessageStore::open(&db_for_bounds)
                    .and_then(|st| st.thread_ts_bounds())
                    .unwrap_or_default()
            })
            .await
            .unwrap_or_default();

            let mut preview_queries = Vec::new();
            let mut full_queries = Vec::new();
            for target in &targets {
                let (from_ts, is_incremental) = local_bounds
                    .get(&target.thread_id)
                    .copied()
                    .filter(|&(_, max_ts)| max_ts > 0)
                    .map_or((0_i64, false), |(_, max_ts)| (max_ts.saturating_add(1), true));
                if is_incremental && target.remote_last_ts > 0 && from_ts > target.remote_last_ts {
                    continue;
                }
                preview_queries.push(Sync2QuerySpec {
                    partition: target.partition.clone(),
                    from: from_ts,
                    to: chat::SYNC2_MAX_TS_RANGE_END,
                    limit: SYNC_V2_PREVIEW_LIMIT,
                });
                full_queries.push(Sync2QuerySpec {
                    partition: target.partition.clone(),
                    from: from_ts,
                    to: chat::SYNC2_MAX_TS_RANGE_END,
                    limit: SYNC_V2_FULL_LIMIT,
                });
            }

            let stages: [(&[Sync2QuerySpec], u8, f32); 2] = [
                (&preview_queries, chat::SYNC2_PRIORITY_HIGH, 0.22),
                (&full_queries, chat::SYNC2_PRIORITY_NORMAL, 0.32),
            ];
            let mut consecutive_chunk_timeouts = 0u8;
            let mut consecutive_ws_recoveries = 0u8;
            let mut skipped_502_chunks = 0usize;
            let mut fulfilled_message_chunks = 0usize;
            let mut empty_502_partitions: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            'v2_stages: for (stage_idx, (stage_queries, priority, base_prog)) in
                stages.into_iter().enumerate()
            {
                let filtered_queries;
                let effective_queries: &[Sync2QuerySpec] =
                    if stage_idx == 1 && !empty_502_partitions.is_empty() {
                        filtered_queries = filter_queries_excluding_partitions(
                            stage_queries,
                            &empty_502_partitions,
                        );
                        &filtered_queries
                    } else {
                        stage_queries
                    };
                if effective_queries.is_empty() {
                    continue;
                }
                let chunks: Vec<&[Sync2QuerySpec]> = effective_queries
                    .chunks(chat::SYNC2_MAX_QUERIES_PER_REQUEST)
                    .collect();
                let n_chunks = chunks.len().max(1);
                for (cidx, chunk) in chunks.into_iter().enumerate() {
                    let mut chunk_ws_retries = 0u8;
                    loop {
                        if PHONE_SYNC_CANCEL.load(Ordering::Relaxed) {
                            failure_reason = Some(SyncFailureReason::UserCancelled);
                            break 'v2_stages;
                        }
                        let chunk_base = base_prog + (cidx as f32 / n_chunks as f32) * 0.10;
                        match start_sync_v2_session_with_queries(
                            s,
                            Sync2RequestType::Message,
                            priority,
                            chunk,
                        )
                        .await
                        {
                            V2StartOutcome::Started {
                                sync_id,
                                progress_rx,
                            } => {
                                match await_sync_v2_session(
                                    &sync_id,
                                    progress_rx,
                                    chunk_base,
                                    0.10 / n_chunks as f32,
                                    &mut on_progress,
                                )
                                .await
                                {
                                    V2SessionWaitOutcome::Fulfilled => {
                                        protocol = PhoneSyncProtocol::V2;
                                        fulfilled_message_chunks += 1;
                                        consecutive_chunk_timeouts = 0;
                                        consecutive_ws_recoveries = 0;
                                        break;
                                    }
                                    V2SessionWaitOutcome::Cancelled => {
                                        failure_reason = Some(SyncFailureReason::UserCancelled);
                                        break 'v2_stages;
                                    }
                                    V2SessionWaitOutcome::Rejected => {
                                        let diag = format_sync_failure_reason(
                                            &SyncFailureReason::UserRejected,
                                        );
                                        failure_reason = Some(SyncFailureReason::UserRejected);
                                        phone_error_summary = Some(diag.clone());
                                        set_last_phone_sync_error(Some(diag));
                                        break 'v2_stages;
                                    }
                                    V2SessionWaitOutcome::Failed {
                                        reason,
                                        diagnostic,
                                        empty_502_evidence,
                                    } => {
                                        if reason == SyncFailureReason::SocketClosed
                                            && protocol == PhoneSyncProtocol::V2
                                            && chunk_ws_retries < 1
                                            && consecutive_ws_recoveries < 2
                                        {
                                            chunk_ws_retries += 1;
                                            consecutive_ws_recoveries += 1;
                                            crate::logger::log_sync(&format!(
                                                "V2 chunk {} lost WebSocket during transfer, waiting for reconnect (recovery {}/2)...",
                                                cidx + 1,
                                                consecutive_ws_recoveries
                                            ));
                                            on_progress(
                                                chunk_base,
                                                "🔄 Kết nối WebSocket tạm ngắt — đang kết nối lại để đồng bộ tiếp…".to_string(),
                                            );
                                            let connected = crate::socket::wait_until_connected(
                                                Duration::from_secs(15),
                                                || PHONE_SYNC_CANCEL.load(Ordering::Relaxed),
                                            )
                                            .await;
                                            if PHONE_SYNC_CANCEL.load(Ordering::Relaxed) {
                                                failure_reason =
                                                    Some(SyncFailureReason::UserCancelled);
                                                break 'v2_stages;
                                            }
                                            if connected {
                                                tokio::time::sleep(Duration::from_millis(250))
                                                    .await;
                                                continue;
                                            }
                                        }
                                        if reason == SyncFailureReason::ProtocolError(502)
                                            && protocol == PhoneSyncProtocol::V2
                                        {
                                            skipped_502_chunks += 1;
                                            consecutive_chunk_timeouts = 0;
                                            if stage_idx == 0 {
                                                empty_502_partitions.extend(
                                                    stage0_verified_empty_502_partitions(
                                                        chunk,
                                                        &empty_502_evidence,
                                                    ),
                                                );
                                            }
                                            crate::logger::log_sync(&format!(
                                                "V2 stage {} chunk {}/{} skipped: error-only 502 across {} partitions (no data on phone)",
                                                stage_idx + 1,
                                                cidx + 1,
                                                n_chunks,
                                                chunk.len()
                                            ));
                                            break;
                                        }
                                        if reason == SyncFailureReason::BatchTimeout
                                            && protocol == PhoneSyncProtocol::V2
                                            && consecutive_chunk_timeouts < 2
                                        {
                                            consecutive_chunk_timeouts += 1;
                                            warnings.push(sanitize_sync_warning(&diagnostic));
                                            break;
                                        }
                                        if reason == SyncFailureReason::BatchTimeout
                                            && sync_v2_imported_count() > 0
                                        {
                                            warnings.push(sanitize_sync_warning(&diagnostic));
                                            break 'v2_stages;
                                        }
                                        let clean_diag = sanitize_sync_warning(&diagnostic);
                                        failure_reason = Some(reason);
                                        phone_error_summary = Some(clean_diag.clone());
                                        set_last_phone_sync_error(Some(clean_diag.clone()));
                                        warnings.push(clean_diag);
                                        break 'v2_stages;
                                    }
                                    V2SessionWaitOutcome::FallbackV1 { reason, diagnostic } => {
                                        let switch_v1 = sync_v2_imported_count() == 0;
                                        if switch_v1 {
                                            should_fallback_v1 = true;
                                        }
                                        let clean_diag =
                                            format_v2_fallback_diagnostic(&diagnostic, switch_v1);
                                        failure_reason = reason;
                                        phone_error_summary = Some(clean_diag.clone());
                                        set_last_phone_sync_error(Some(clean_diag.clone()));
                                        warnings.push(clean_diag);
                                        break 'v2_stages;
                                    }
                                }
                            }
                            V2StartOutcome::InstantFallbackV1 { reason, diagnostic } => {
                                let switch_v1 = sync_v2_imported_count() == 0;
                                if switch_v1 {
                                    should_fallback_v1 = true;
                                }
                                let clean_diag =
                                    format_v2_fallback_diagnostic(&diagnostic, switch_v1);
                                failure_reason = Some(reason);
                                phone_error_summary = Some(clean_diag.clone());
                                set_last_phone_sync_error(Some(clean_diag.clone()));
                                warnings.push(clean_diag);
                                break 'v2_stages;
                            }
                            V2StartOutcome::Failed { reason, diagnostic } => {
                                let clean_diag = sanitize_sync_warning(&diagnostic);
                                failure_reason = Some(reason);
                                phone_error_summary = Some(clean_diag.clone());
                                set_last_phone_sync_error(Some(clean_diag.clone()));
                                warnings.push(clean_diag);
                                break 'v2_stages;
                            }
                        }
                    }
                }
            }
            if skipped_502_chunks > 0 {
                crate::logger::log_sync(&format!(
                    "V2 summary: fulfilled_chunks={fulfilled_message_chunks}, skipped_502_chunks={skipped_502_chunks}, empty_502_partitions={}",
                    empty_502_partitions.len()
                ));
                if fulfilled_message_chunks == 0
                    && sync_v2_imported_count() == 0
                    && failure_reason.is_none()
                {
                    warnings.push(format!(
                        "Điện thoại bỏ qua {skipped_502_chunks} nhóm hội thoại không có dữ liệu hoặc báo mã 502"
                    ));
                }
            }
        }

        if should_fallback_v1 && !PHONE_SYNC_CANCEL.load(Ordering::Relaxed) {
            crate::logger::log_sync("Chuyển sang Sync V1 (pull_mobile_msg cmd 12000)");
            set_last_mobile_sync_status(None);
            let mut v1_request = None;
            if !pub_key.is_empty() {
                PHONE_SYNC_V1_REQUESTED.store(true, Ordering::Release);
                let request = PhoneSyncV1Request;
                match chat::request_phone_sync(s, &pub_key).await {
                    Ok(resp) => {
                        let ec = resp.get("error_code").and_then(serde_json::Value::as_i64);
                        let code = ec.map_or_else(|| "missing".to_owned(), |c| c.to_string());
                        crate::logger::log_sync(&format!(
                            "V1 pull_mobile_msg response: error_code={code}"
                        ));
                        if ec == Some(0) {
                            v1_request = Some(request);
                            on_progress(
                                0.15,
                                "📲 Đã gửi yêu cầu đồng bộ V1 tới Zalo trên điện thoại — hãy mở Zalo và bấm 'Đồng bộ'…".to_string(),
                            );
                        } else {
                            let em = resp
                                .get("error_message")
                                .and_then(|v| v.as_str())
                                .unwrap_or("máy chủ từ chối yêu cầu đồng bộ V1");
                            let err = format!("⚠️ Yêu cầu đồng bộ V1 thất bại (code {code}): {em}");
                            phone_error_summary = Some(err.clone());
                            set_last_phone_sync_error(Some(err.clone()));
                            on_progress(0.15, err);
                        }
                    }
                    Err(e) => {
                        crate::logger::log_sync(&format!("V1 pull_mobile_msg FAIL: {e}"));
                        let err = format!("⚠️ Không gửi được yêu cầu đồng bộ tới điện thoại: {e}");
                        phone_error_summary = Some(err.clone());
                        set_last_phone_sync_error(Some(err.clone()));
                        on_progress(0.15, err);
                    }
                }
            } else {
                let err = "⚠️ Không tạo được khoá RSA đồng bộ cho điện thoại".to_string();
                phone_error_summary = Some(err.clone());
                set_last_phone_sync_error(Some(err.clone()));
                on_progress(0.15, err);
            }

            if v1_request.is_some() {
                let deadline = std::time::Instant::now() + Duration::from_secs(90);
                let mut confirmed = false;
                let mut rejected = false;
                while std::time::Instant::now() < deadline {
                    if PHONE_SYNC_CANCEL.load(Ordering::Relaxed) {
                        let _ = chat::cancel_phone_sync(s, &pub_key).await;
                        failure_reason = Some(SyncFailureReason::UserCancelled);
                        return Ok(PhoneSyncReport {
                            protocol,
                            failure_reason,
                            warnings,
                            ..PhoneSyncReport::default()
                        });
                    }
                    if let Some(st) = last_mobile_sync_status().as_deref() {
                        if st.contains("Lỗi") || st.contains("Không thể") || st.contains("thất bại") {
                            phone_error_summary = Some(st.to_string());
                            set_last_phone_sync_error(Some(st.to_string()));
                            on_progress(1.0, st.to_string());
                            break;
                        } else if st.contains("từ chối") {
                            rejected = true;
                            failure_reason = Some(SyncFailureReason::UserRejected);
                            phone_error_summary = Some(st.to_string());
                            set_last_phone_sync_error(Some(st.to_string()));
                            on_progress(1.0, st.to_string());
                            break;
                        } else if st.contains("đã xác nhận")
                            || st.contains("đang nén")
                            || st.contains("giải mã")
                            || st.contains("Đang tải và giải mã")
                            || st.contains("thành công")
                        {
                            confirmed = true;
                            on_progress(0.40, st.to_string());
                            break;
                        } else {
                            on_progress(0.20, st.to_string());
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }

                if rejected {
                    let _ = chat::cancel_phone_sync(s, &pub_key).await;
                    return Ok(PhoneSyncReport {
                        protocol,
                        failure_reason,
                        error: phone_error_summary,
                        warnings,
                        ..PhoneSyncReport::default()
                    });
                }

                if confirmed {
                    let finish_deadline = std::time::Instant::now() + Duration::from_secs(180);
                    let mut ok = false;
                    let mut v1_failed = false;
                    while std::time::Instant::now() < finish_deadline {
                        if PHONE_SYNC_CANCEL.load(Ordering::Relaxed) {
                            break;
                        }
                        if let Some(st) = last_mobile_sync_status().as_deref() {
                            if st.contains("thành công") {
                                ok = true;
                                protocol = PhoneSyncProtocol::V1;
                                failure_reason = None;
                                phone_error_summary = None;
                                set_last_phone_sync_error(None);
                                warnings.clear();
                                on_progress(0.95, st.to_string());
                                break;
                            } else if st.contains("Lỗi")
                                || st.contains("Không thể")
                                || st.contains("thất bại")
                            {
                                v1_failed = true;
                                phone_error_summary = Some(st.to_string());
                                set_last_phone_sync_error(Some(st.to_string()));
                                on_progress(1.0, st.to_string());
                                break;
                            } else {
                                on_progress(0.70, st.to_string());
                            }
                        }
                        tokio::time::sleep(Duration::from_millis(500)).await;
                    }
                    let cancelled = PHONE_SYNC_CANCEL.load(Ordering::Relaxed);
                    if !ok && !v1_failed && !cancelled {
                        let err = "⚠️ Hết thời gian chờ dữ liệu đồng bộ V1 từ điện thoại".to_string();
                        failure_reason = Some(SyncFailureReason::BatchTimeout);
                        phone_error_summary = Some(err.clone());
                        set_last_phone_sync_error(Some(err.clone()));
                        on_progress(1.0, err);
                    }
                    if cancelled {
                        let _ = chat::cancel_phone_sync(s, &pub_key).await;
                    } else if let Some(pub_k) = get_sync_public_key() {
                        let _ = chat::clean_sync(s, &pub_k).await;
                    }
                    clear_sync_keys();
                } else {
                    if failure_reason.is_none() {
                        failure_reason = Some(SyncFailureReason::ConnectTimeout);
                    }
                    let _ = chat::cancel_phone_sync(s, &pub_key).await;
                }
            }
        }

        let pending_media = drain_sync_media_actions();
        if !pending_media.is_empty() && !PHONE_SYNC_CANCEL.load(Ordering::Relaxed) {
            let sync_list = serde_json::Value::Array(pending_media);
            if let Err(err) = chat::submit_sync_media_actions(s, &sync_list).await {
                crate::logger::log_sync(&format!("submit_sync_media_actions failed: {err}"));
            }
        }
    }
    if PHONE_SYNC_CANCEL.load(Ordering::Relaxed) {
        let _ = chat::cancel_phone_sync(s, &pub_key).await;
        let committed = committed_phone_imports_for_run(send_phone_prompt);
        return Ok(PhoneSyncReport {
            protocol,
            added: committed,
            phone_added: committed,
            conversations_discovered,
            failure_reason: Some(SyncFailureReason::UserCancelled),
            warnings,
            ..PhoneSyncReport::default()
        });
    }
    // Phase 1b: Synchronize pinned conversations from server (/api/pinconvers/list, #87)
    on_progress(
        0.18,
        "📌 Đang đồng bộ danh sách hội thoại đã ghim từ máy chủ Zalo…".to_string(),
    );
    if let Ok(pinned_val) = chat::get_pinned(s).await {
        if let Some(pinned_ids) = chat::parse_pinned_conversations_checked(&pinned_val) {
            chat::apply_pinned_threads(threads, &pinned_ids);
        }
    }

    if PHONE_SYNC_CANCEL.load(Ordering::Relaxed) {
        let _ = chat::cancel_phone_sync(s, &pub_key).await;
        let committed = committed_phone_imports_for_run(send_phone_prompt);
        return Ok(PhoneSyncReport {
            protocol,
            added: committed,
            phone_added: committed,
            conversations_discovered,
            failure_reason: Some(SyncFailureReason::UserCancelled),
            warnings,
            ..PhoneSyncReport::default()
        });
    }

    // Phase 2: Drain `lp_chat` only when native WebSocket is offline (matches Zalo PC,
    // which relies on WS 510/511 pull instead of web HTTP long-polling when socket is open).
    if !crate::socket::is_connected() {
        on_progress(
            0.22,
            "📥 WebSocket ngoại tuyến — nhận hàng đợi tin nhắn dự phòng qua HTTP…".to_string(),
        );
        for batch_idx in 0..5 {
            if PHONE_SYNC_CANCEL.load(Ordering::Relaxed) {
                let _ = chat::cancel_phone_sync(s, &pub_key).await;
                return Ok(PhoneSyncReport {
                    warnings,
                    ..PhoneSyncReport::default()
                });
            }
            let lp_res = {
                let mut ps = poll_state.lock().await;
                chat::get_chat_from_polling(s, &mut ps).await
            };
            let lp_resp = match lp_res {
                Ok(response) => response,
                Err(error) => {
                    warnings.push(format!("Hàng đợi tin nhắn: {}", sync_error_summary(&error)));
                    break;
                }
            };
            chat::merge_previews(threads, &lp_resp);
            if let Some(data_node) = lp_resp.get("data") {
                crate::unread::merge_read_points(threads, data_node);
            }
            let data_node = lp_resp.get("data").unwrap_or(&lp_resp);
            let more = data_node
                .get("more")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(0);
            let has_reset = data_node
                .get("resetLastActionId")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|r| !r.is_empty() && r != "0");
            on_progress(
                0.22 + (batch_idx as f32 + 1.0) * 0.04,
                format!("📥 Đã nhận lô hàng đợi #{} từ điện thoại…", batch_idx + 1),
            );
            if more == 0 && !has_reset {
                break;
            }
        }
    }

    // Phase 3: Batch-query `/api/preloadconvers/get-last-msgs` across all 1-1 and group conversations
    on_progress(
        0.45,
        "🔄 Đang đồng bộ tin nhắn các cuộc trò chuyện 1-1 & nhóm…".to_string(),
    );
    match chat::get_last_msgs(s, &[]).await {
        Ok(response) => chat::merge_previews(threads, &response),
        Err(error) => warnings.push(format!(
            "Tải danh sách hội thoại: {}",
            sync_error_summary(&error)
        )),
    }
    chat::prune_invalid_placeholder_threads(threads);
    let known_ids: Vec<String> = threads
        .iter()
        .filter(|t| !t.id.is_empty() && chat::is_valid_numeric_thread_id(&t.id))
        .map(|t| {
            if t.is_group {
                chat::group_wire_id(&t.id)
            } else {
                t.id.clone()
            }
        })
        .collect();
    let chunks: Vec<&[String]> = known_ids.chunks(25).collect();
    let total_chunks = chunks.len().max(1);
    for (idx, chunk) in chunks.into_iter().enumerate() {
        if PHONE_SYNC_CANCEL.load(Ordering::Relaxed) {
            let _ = chat::cancel_phone_sync(s, &pub_key).await;
            break;
        }
        match chat::get_last_msgs(s, chunk).await {
            Ok(response) => chat::merge_previews(threads, &response),
            Err(error) => warnings.push(format!(
                "Tải tin nhắn xem trước lô {}: {}",
                idx + 1,
                sync_error_summary(&error)
            )),
        }
        let frac = 0.45 + 0.25 * ((idx + 1) as f32 / total_chunks as f32);
        on_progress(
            frac,
            format!(
                "🔄 Đang đồng bộ hội thoại 1-1 & nhóm ({}/{total_chunks} nhóm lô)…",
                idx + 1
            ),
        );
        tokio::time::sleep(Duration::from_millis(120)).await;
    }

    // Phase 4: Sync Cloud & group conversations via `/api/cm/getrecentv2` + `/api/cm/getoldv2`
    let send2me_id = s
        .login
        .as_ref()
        .map(|l| l.send2me_id.clone())
        .unwrap_or_default();
    let cm_targets: Vec<usize> = threads
        .iter()
        .enumerate()
        .filter(|(_, t)| {
            !t.id.is_empty()
                && (t.is_group
                    || t.name.contains("Cloud của tôi")
                    || (!send2me_id.is_empty() && t.id == send2me_id))
        })
        .map(|(i, _)| i)
        .collect();
    let total_cm = cm_targets.len().max(1);
    for (pos, tidx) in cm_targets.into_iter().enumerate() {
        if PHONE_SYNC_CANCEL.load(Ordering::Relaxed) {
            let _ = chat::cancel_phone_sync(s, &pub_key).await;
            break;
        }
        let (tid, tname) = {
            let t = &threads[tidx];
            (t.id.clone(), t.name.clone())
        };
        let frac = 0.70 + 0.25 * ((pos + 1) as f32 / total_cm as f32);
        on_progress(
            frac,
            format!("☁️ Đang đồng bộ lịch sử: {tname} ({}/{total_cm})…", pos + 1),
        );
        match chat::get_cloud_messages(s, &tid, "0", false, PAGE).await {
            Ok(response) => {
                chat::merge_group_history(&mut threads[tidx], &response);
                let (has_more, is_old, last_msg_id) = chat::parse_cloud_page_meta(&response);
                if has_more {
                    if let Some(oldest) = last_msg_id.or_else(|| next_cursor(&threads[tidx], "")) {
                        match chat::get_cloud_messages(s, &tid, &oldest, is_old, PAGE).await {
                            Ok(old_response) => {
                                chat::merge_group_history(&mut threads[tidx], &old_response);
                            }
                            Err(error) if chat::is_cloud_stop_retry(&error) => {}
                            Err(error) => warnings.push(format!(
                                "Tải trang lịch sử Cloud/Nhóm: {}",
                                sync_error_summary(&error)
                            )),
                        }
                    } else {
                        warnings.push(
                            "Cloud/Nhóm: máy chủ báo còn lịch sử nhưng không có mốc phân trang"
                                .into(),
                        );
                    }
                }
            }
            Err(error) if chat::is_cloud_stop_retry(&error) => {}
            Err(error) => warnings.push(format!(
                "Tải lịch sử Cloud/Nhóm: {}",
                sync_error_summary(&error)
            )),
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }

    // Phase 5: Resolve contact/group display names, deduplicate, and persist to per-account SQLite & cache
    let uin_str = s.login.as_ref().map(|l| l.uin.clone()).unwrap_or_default();
    let db_path = store::db_path_for_account(&uin_str);
    on_progress(
        0.96,
        format!("💾 Đang lưu tin nhắn đã đồng bộ vào cơ sở dữ liệu {db_path}…"),
    );
    chat::resolve_thread_names(s, threads).await;
    chat::deduplicate_threads(threads, None);

    let mut snapshot = threads.clone();
    let db_path_clone = db_path.clone();
    let uin_for_cache = uin_str.clone();
    let (db_added, hydrated_threads) = tokio::task::spawn_blocking(move || -> Result<(usize, Vec<Thread>)> {
        chat::with_account_storage_lock(|| {
            let mut st = MessageStore::open(&db_path_clone)?;
            if crate::account_manager::is_safe_uin(&uin_for_cache) {
                st.ensure_storage_owner(&uin_for_cache)?;
            }
            let n = store::persist_threads(&mut st, &snapshot)?;
            let _ = st.hydrate_threads(&mut snapshot, 100);
            chat::save_threads_cache_for(&uin_for_cache, &snapshot);
            Ok((n, snapshot))
        })
    })
    .await??;
    *threads = hydrated_threads;
    chat::resolve_thread_names(s, threads).await;
    chat::deduplicate_threads(threads, None);
    chat::save_threads_cache_for(&uin_str, threads);
    let phone_added = committed_phone_imports_for_run(send_phone_prompt);
    let cloud_added = db_added;
    let added = cloud_added + phone_added;
    let active_threads = threads.iter().filter(|t| !t.messages.is_empty()).count();
    let final_msg = if !warnings.is_empty() {
        format!(
            "⚠️ Đồng bộ chưa đầy đủ: +{added} tin nhắn ({active_threads} hội thoại), {} cảnh báo (vd. {})",
            warnings.len(),
            warnings[0]
        )
    } else if phone_added > 0 {
        format!(
            "🎉 Đã đồng bộ +{phone_added} tin từ điện thoại & +{cloud_added} tin Cloud/Nhóm ({active_threads} hội thoại)"
        )
    } else if let Some(phone_note) = last_mobile_sync_status() {
        format!(
            "{phone_note} · Đã đồng bộ Cloud/Nhóm: +{added} tin nhắn ({active_threads} hội thoại)"
        )
    } else {
        format!("✅ Đã đồng bộ Cloud/Nhóm: +{added} tin nhắn ({active_threads} hội thoại).")
    };
    on_progress(1.0, final_msg);
    Ok(PhoneSyncReport {
        protocol,
        added,
        phone_added,
        cloud_added,
        active_threads,
        conversations_discovered,
        failure_reason,
        error: phone_error_summary,
        warnings,
    })
}

/// Maximum compressed size accepted for a V1 mobile backup download (`256 MiB`).
pub const MAX_V1_BACKUP_COMPRESSED_BYTES: usize = 256 * 1024 * 1024;
/// Maximum decompressed size accepted for a V1 mobile backup XZ stream or TOC entry (`64 MiB`).
pub const MAX_V1_BACKUP_DECOMPRESSED_BYTES: usize = 64 * 1024 * 1024;
/// Maximum number of TOC entries accepted in a V1 mobile backup container.
pub const MAX_V1_BACKUP_FILES: usize = 100_000;
/// Maximum byte length accepted for a single V1 backup TOC entry name.
pub const MAX_V1_TOC_NAME_LEN: usize = 1024;
/// Download timeout for V1 mobile backup containers (`60_000 ms`).
const V1_BACKUP_DOWNLOAD_TIMEOUT: Duration = Duration::from_millis(60_000);

/// Writer wrapper that enforces a hard byte cap to prevent decompression bombs.
pub struct LimitedWriter {
    buf: Vec<u8>,
    limit: usize,
}

impl LimitedWriter {
    /// Create a bounded writer that rejects writes exceeding `limit` bytes.
    pub fn new(limit: usize) -> Self {
        Self {
            buf: Vec::new(),
            limit,
        }
    }

    /// Consume the writer and return the accumulated bytes.
    pub fn into_inner(self) -> Vec<u8> {
        self.buf
    }
}

impl std::io::Write for LimitedWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if self.buf.len().saturating_add(data.len()) > self.limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "decompressed V1 backup exceeds maximum size ({} bytes)",
                    self.limit
                ),
            ));
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// RAII guard that removes a temporary directory and all decrypted files inside it on drop.
pub struct TempDirGuard {
    path: std::path::PathBuf,
}

impl TempDirGuard {
    /// Create a new unique temporary directory under `std::env::temp_dir()` with CSPRNG suffix
    /// and exclusive `create` (`0o700` on Unix from creation).
    pub fn create(prefix: &str) -> Result<Self> {
        let base = std::env::temp_dir();
        let mut last_err: Option<std::io::Error> = None;
        for _ in 0..8 {
            let mut entropy = [0_u8; 16];
            getrandom::fill(&mut entropy)
                .map_err(|e| anyhow::anyhow!("CSPRNG failed creating temp dir: {e}"))?;
            let path = base.join(format!("{prefix}_{}", hex_encode(&entropy)));
            #[cfg(unix)]
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(not(unix))]
            let builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    last_err = Some(err);
                }
                Err(err) => return Err(err.into()),
            }
        }
        Err(last_err
            .unwrap_or_else(|| std::io::Error::new(std::io::ErrorKind::AlreadyExists, "temp dir collision"))
            .into())
    }

    /// Wrap an existing directory path so it is deleted when this guard drops.
    pub fn from_path(path: std::path::PathBuf) -> Self {
        Self { path }
    }

    /// Return the path of the guarded temporary directory.
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Decoded V1 `ZDB4.0` container table-of-contents and decompressed concatenated payload.
pub struct ParsedV1Backup {
    pub toc: Vec<(String, usize)>,
    pub fids: Vec<i64>,
    pub gids: Vec<i64>,
    pub payload: Vec<u8>,
}

fn decode_hex_bytes(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    let bytes = hex.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

/// Verify a downloaded V1 mobile backup payload against an optional hex checksum.
///
/// Supports 32-char MD5 hex and 64-char SHA-256 hex (case-insensitive) using constant-time
/// comparison via [`subtle::ConstantTimeEq`]. Empty or absent checksums are skipped.
pub fn verify_v1_backup_checksum(data: &[u8], expected_checksum: Option<&str>) -> Result<()> {
    use subtle::ConstantTimeEq;

    let Some(raw) = expected_checksum.map(str::trim).filter(|c| !c.is_empty()) else {
        return Ok(());
    };
    let expected_bytes = decode_hex_bytes(raw)
        .ok_or_else(|| anyhow::anyhow!("invalid V1 backup checksum format"))?;
    match expected_bytes.len() {
        16 => {
            use md5::Digest;
            let actual = md5::Md5::digest(data);
            if !bool::from(actual.as_slice().ct_eq(&expected_bytes)) {
                anyhow::bail!("V1 backup MD5 checksum mismatch");
            }
            Ok(())
        }
        32 => {
            use sha2::Digest;
            let actual = sha2::Sha256::digest(data);
            if !bool::from(actual.as_slice().ct_eq(&expected_bytes)) {
                anyhow::bail!("V1 backup SHA-256 checksum mismatch");
            }
            Ok(())
        }
        _ => anyhow::bail!(
            "unsupported V1 backup checksum length: {} hex chars",
            raw.len()
        ),
    }
}

/// Validate a V1 container TOC entry path and return its sanitized file name.
///
/// Rejects NUL bytes, backslashes, absolute paths, drive prefixes, and `..` traversal components.
pub fn validate_v1_toc_path(raw_name: &str) -> Result<String> {
    if raw_name.is_empty() {
        return Ok(String::new());
    }
    if raw_name.len() > MAX_V1_TOC_NAME_LEN {
        anyhow::bail!("V1 backup TOC path exceeds maximum length ({MAX_V1_TOC_NAME_LEN})");
    }
    if raw_name.contains('\0') {
        anyhow::bail!("V1 backup TOC path contains NUL byte");
    }
    if raw_name.contains('\\') {
        anyhow::bail!("V1 backup TOC path contains backslash");
    }
    if raw_name.starts_with('/') {
        anyhow::bail!("V1 backup TOC path must not be absolute");
    }
    let path = std::path::Path::new(raw_name);
    if path.is_absolute() {
        anyhow::bail!("V1 backup TOC path must not be absolute");
    }
    for comp in path.components() {
        match comp {
            std::path::Component::ParentDir
            | std::path::Component::RootDir
            | std::path::Component::Prefix(_) => {
                anyhow::bail!("V1 backup TOC path contains forbidden traversal component");
            }
            std::path::Component::CurDir | std::path::Component::Normal(_) => {}
        }
    }
    let safe_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow::anyhow!("V1 backup TOC path has no valid file name"))?;
    if safe_name == "." || safe_name == ".." {
        anyhow::bail!("V1 backup TOC path resolves to invalid file name");
    }
    let stem = safe_name
        .strip_suffix(".db")
        .ok_or_else(|| anyhow::anyhow!("V1 backup TOC file name must end with .db"))?;
    let digits = stem.strip_prefix("group_").unwrap_or(stem);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        anyhow::bail!("V1 backup TOC file name must match <digits>.db or group_<digits>.db");
    }
    Ok(safe_name.to_owned())
}

/// Decompress an XZ-compressed V1 backup payload slice into a bounded buffer.
pub fn decompress_v1_xz_with_limit(xz_slice: &[u8], max_bytes: usize) -> Result<Vec<u8>> {
    let end_pos = xz_slice
        .windows(2)
        .rposition(|w| w == b"YZ")
        .ok_or_else(|| anyhow::anyhow!("XZ footer not found"))?
        + 2;
    let mut cursor = std::io::Cursor::new(&xz_slice[..end_pos]);
    let mut writer = LimitedWriter::new(max_bytes);
    lzma_rs::xz_decompress(&mut cursor, &mut writer)?;
    Ok(writer.into_inner())
}

/// Decrypt a V1 `ZDB4.0` mobile backup container, validate its TOC, and decompress its XZ payload
/// under strict size and entry count limits.
pub fn decrypt_and_parse_v1_backup(
    crypt_data: &[u8],
    raw_key: &[u8],
    max_decompressed_bytes: usize,
) -> Result<ParsedV1Backup> {
    use aes::cipher::{BlockDecryptMut, KeyIvInit};
    use zeroize::Zeroize;

    if crypt_data.len() < 48 {
        anyhow::bail!("backup file too small: {} bytes", crypt_data.len());
    }
    if raw_key.len() < 16 {
        anyhow::bail!("decrypted V1 backup key too short: {} bytes", raw_key.len());
    }

    let mut hex_key: String = raw_key.iter().map(|b| format!("{b:02X}")).collect();
    let mut key_32 = [0u8; 32];
    key_32.copy_from_slice(&hex_key.as_bytes()[..32]);
    hex_key.zeroize();

    type Aes256CbcDec = cbc::Decryptor<aes::Aes256>;

    let chunk_size = 65_536;
    let iv_zero = [0u8; 16];
    let mut decrypted = Vec::with_capacity(crypt_data.len());

    let dec_res = (|| -> Result<()> {
        for chunk in crypt_data.chunks(chunk_size) {
            let rem = chunk.len() % 16;
            let aligned_len = chunk.len() - rem;
            let mut buf = chunk[..aligned_len].to_vec();

            let dec = Aes256CbcDec::new((&key_32).into(), &iv_zero.into());
            dec.decrypt_padded_mut::<cipher::block_padding::NoPadding>(&mut buf)
                .map_err(|e| anyhow::anyhow!("{e:?}"))?;

            decrypted.extend_from_slice(&buf);
            if rem > 0 {
                decrypted.extend_from_slice(&chunk[aligned_len..]);
            }
        }
        Ok(())
    })();
    key_32.zeroize();
    dec_res?;

    let magic = decrypted.get(..7).unwrap_or_default();
    if magic != b"ZDB4.0\0" {
        anyhow::bail!("invalid backup container magic: {magic:?}");
    }

    let mut offset = 14;
    if offset + 4 > decrypted.len() {
        anyhow::bail!("truncated container header");
    }
    let n_files = u32::from_be_bytes(decrypted[offset..offset + 4].try_into()?) as usize;
    offset += 4;
    if n_files > MAX_V1_BACKUP_FILES {
        anyhow::bail!("V1 backup container file count exceeds limit: {n_files}");
    }

    let mut toc = Vec::with_capacity(n_files.min(1024));
    let mut seen_names = std::collections::HashSet::with_capacity(n_files.min(1024));
    let mut fids = Vec::new();
    let mut gids = Vec::new();

    for _ in 0..n_files {
        if offset + 4 > decrypted.len() {
            anyhow::bail!("truncated V1 backup TOC entry: missing name length");
        }
        let name_len = u32::from_be_bytes(decrypted[offset..offset + 4].try_into()?) as usize;
        offset += 4;
        if name_len > MAX_V1_TOC_NAME_LEN {
            anyhow::bail!(
                "V1 backup TOC name length exceeds limit ({name_len} > {MAX_V1_TOC_NAME_LEN})"
            );
        }
        let Some(name_end) = offset.checked_add(name_len) else {
            anyhow::bail!("V1 backup TOC name length overflow");
        };
        if name_end > decrypted.len() {
            anyhow::bail!("truncated V1 backup TOC entry: missing name bytes");
        }
        let raw_name = std::str::from_utf8(&decrypted[offset..name_end])
            .map_err(|_| anyhow::anyhow!("V1 backup TOC name is not valid UTF-8"))?
            .to_owned();
        offset = name_end;
        if offset + 4 > decrypted.len() {
            anyhow::bail!("truncated V1 backup TOC entry: missing entry size");
        }
        let size = u32::from_be_bytes(decrypted[offset..offset + 4].try_into()?) as usize;
        offset += 4;

        if size > max_decompressed_bytes {
            anyhow::bail!(
                "V1 backup TOC entry size exceeds limit ({size} > {max_decompressed_bytes})"
            );
        }

        let safe_name = validate_v1_toc_path(&raw_name)?;
        if safe_name.is_empty() {
            toc.push((String::new(), size));
            continue;
        }
        if !seen_names.insert(safe_name.clone()) {
            anyhow::bail!("duplicate V1 backup TOC entry: {safe_name}");
        }
        let stem = safe_name.trim_end_matches(".db");
        if let Some(rest) = stem.strip_prefix("group_") {
            if let Ok(gid) = rest.parse::<i64>() {
                gids.push(gid);
            }
        } else if let Ok(fid) = stem.parse::<i64>() {
            fids.push(fid);
        }

        toc.push((safe_name, size));
    }
    let toc_end = offset;

    if toc_end >= decrypted.len() {
        anyhow::bail!("corrupted container: toc extends beyond payload");
    }
    let payload = decompress_v1_xz_with_limit(&decrypted[toc_end..], max_decompressed_bytes)?;

    Ok(ParsedV1Backup {
        toc,
        fids,
        gids,
        payload,
    })
}

/// Download, decrypt, decompress and ingest a mobile backup container (`.db.crypt`)
/// into `accounts/<uin>_history.db` and hydrate `accounts/<uin>_threads.json`.
pub async fn import_mobile_backup_container(
    s: &Session,
    url: &str,
    encrypted_key: &str,
) -> Result<usize> {
    import_mobile_backup_container_with_checksum(s, url, encrypted_key, None).await
}

/// Download, verify checksum, decrypt, decompress, and ingest a V1 mobile backup container
/// (`.db.crypt`) into `accounts/<uin>_history.db` and hydrate `accounts/<uin>_threads.json`.
pub async fn import_mobile_backup_container_with_checksum(
    s: &Session,
    url: &str,
    encrypted_key: &str,
    checksum: Option<&str>,
) -> Result<usize> {
    use base64::Engine;
    use rsa::Pkcs1v15Encrypt;
    use serde_json::json;
    use std::collections::{HashMap, HashSet};
    use zeroize::Zeroize;

    if url.trim().is_empty() {
        anyhow::bail!("empty backup url");
    }
    if encrypted_key.trim().is_empty() {
        anyhow::bail!("encrypted_key is empty");
    }

    let (priv_key, pub_key_b64) = get_sync_keys()
        .ok_or_else(|| anyhow::anyhow!("Không tìm thấy khoá RSA phiên đồng bộ hiện tại"))?;

    let req = s.build_trusted_download_request(url, V1_BACKUP_DOWNLOAD_TIMEOUT)?;

    let uin = s.login.as_ref().map(|l| l.uin.clone()).unwrap_or_default();
    let sek = s.zpw_sek.clone().unwrap_or_default();
    let cookie_hdr = format!("zpw_sek={sek}; zpw_uin={uin}");

    let mut resp = req
        .header("Cookie", cookie_hdr)
        .header("User-Agent", "ZaloPC-win32-26.11.12")
        .send()
        .await?;

    if !resp.status().is_success() {
        anyhow::bail!("failed to download backup: HTTP {}", resp.status());
    }

    if let Some(content_len) = resp.content_length() {
        if content_len > MAX_V1_BACKUP_COMPRESSED_BYTES as u64 {
            anyhow::bail!(
                "backup download exceeds maximum compressed size ({MAX_V1_BACKUP_COMPRESSED_BYTES} bytes)"
            );
        }
    }

    let mut crypt_data = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if crypt_data.len().saturating_add(chunk.len()) > MAX_V1_BACKUP_COMPRESSED_BYTES {
            anyhow::bail!(
                "backup download exceeds maximum compressed size ({MAX_V1_BACKUP_COMPRESSED_BYTES} bytes)"
            );
        }
        crypt_data.extend_from_slice(&chunk);
    }
    if crypt_data.len() < 48 {
        anyhow::bail!("backup file too small: {} bytes", crypt_data.len());
    }

    let encrypted_key_owned = encrypted_key.to_owned();
    let checksum_owned = checksum.map(str::to_owned);

    let (temp_dir_guard, extracted_files, fids, gids, all_fids) =
        tokio::task::spawn_blocking(move || -> Result<_> {
            verify_v1_backup_checksum(&crypt_data, checksum_owned.as_deref())?;

            let enc_bytes =
                base64::engine::general_purpose::STANDARD.decode(&encrypted_key_owned)?;
            let mut raw_key = priv_key.decrypt(Pkcs1v15Encrypt, &enc_bytes)?;
            let parsed_res = decrypt_and_parse_v1_backup(
                &crypt_data,
                &raw_key,
                MAX_V1_BACKUP_DECOMPRESSED_BYTES,
            );
            raw_key.zeroize();
            let parsed = parsed_res?;

            let mut total_toc_len: usize = 0;
            for (_, size) in &parsed.toc {
                let Some(next) = total_toc_len.checked_add(*size) else {
                    anyhow::bail!("V1 backup TOC entry offset overflow");
                };
                if next > parsed.payload.len() {
                    anyhow::bail!(
                        "V1 backup TOC exceeds decompressed payload ({next} > {})",
                        parsed.payload.len()
                    );
                }
                total_toc_len = next;
            }

            let temp_dir_guard = TempDirGuard::create("ctdozlite_sync")?;
            let mut curr_offset: usize = 0;
            let mut extracted_files: Vec<(String, std::path::PathBuf, Option<i64>, bool)> =
                Vec::new();
            let mut seen_fids: HashSet<i64> = parsed.fids.iter().copied().collect();
            let mut all_fids: Vec<i64> = parsed.fids.clone();

            for (name, size) in &parsed.toc {
                let Some(next_offset) = curr_offset.checked_add(*size) else {
                    anyhow::bail!("V1 backup TOC entry offset overflow");
                };
                if next_offset > parsed.payload.len() {
                    anyhow::bail!("V1 backup TOC exceeds decompressed payload");
                }
                let db_bytes = &parsed.payload[curr_offset..next_offset];
                curr_offset = next_offset;
                if name.is_empty() {
                    continue;
                }
                let stem = name.trim_end_matches(".db");
                let is_group_db = stem.starts_with("group_");
                let file_fid = if is_group_db {
                    None
                } else {
                    stem.parse::<i64>().ok()
                };
                let temp_db_path = temp_dir_guard.path().join(name);
                let mut open_opts = std::fs::OpenOptions::new();
                open_opts.write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    open_opts.mode(0o600);
                }
                let Ok(mut temp_file) = open_opts.open(&temp_db_path) else {
                    continue;
                };
                if std::io::Write::write_all(&mut temp_file, db_bytes).is_err() {
                    continue;
                }
                drop(temp_file);
                if let Ok(conn) = open_untrusted_v1_sqlite(&temp_db_path) {
                    if let Ok(mut stmt) =
                        conn.prepare("SELECT DISTINCT SenderId FROM ChatContent WHERE SenderId > 0")
                    {
                        if let Ok(rows) = stmt.query_map([], |row| row.get::<_, i64>(0)) {
                            for sid in rows.flatten() {
                                if sid > 0 && seen_fids.insert(sid) {
                                    all_fids.push(sid);
                                }
                            }
                        }
                    }
                }
                extracted_files.push((name.clone(), temp_db_path, file_fid, is_group_db));
            }

            Ok((
                temp_dir_guard,
                extracted_files,
                parsed.fids,
                parsed.gids,
                all_fids,
            ))
        })
        .await??;

    let requested_fids: HashSet<i64> = fids.iter().copied().collect();
    let mut fid_to_uid: HashMap<i64, String> = HashMap::new();
    let mut id_map: HashMap<String, String> = HashMap::new();
    let fid_chunks: Vec<&[i64]> = if all_fids.is_empty() {
        Vec::new()
    } else {
        all_fids.chunks(200).collect()
    };
    let gid_chunks: Vec<&[i64]> = if gids.is_empty() {
        Vec::new()
    } else {
        gids.chunks(200).collect()
    };
    let n_calls = fid_chunks.len().max(gid_chunks.len());
    for i in 0..n_calls {
        let f_slice = fid_chunks.get(i).copied().unwrap_or(&[]);
        let g_slice = gid_chunks.get(i).copied().unwrap_or(&[]);
        let noise_body = json!({
            "fids": f_slice,
            "gids": g_slice
        });
        let enc_params = s.encoded_params(&noise_body)?;
        let znoise_path = format!("/api/znoise?{}", s.common_params());
        let resp = s
            .post_endpoint_form("zwid", &znoise_path, format!("params={enc_params}"))
            .await?;
        let dec = s.maybe_decrypt(resp, s.session_key_bytes()).await;
        if let Some(data) = dec.get("data") {
            if let Some(arr) = data.get("fids").and_then(|v| v.as_array()) {
                for (fid, thread_id_val) in f_slice.iter().zip(arr.iter()) {
                    if let Some(tid) = thread_id_val.as_str() {
                        let tid_str = crate::chat::canonical_thread_id(tid, false);
                        if !tid_str.is_empty() {
                            fid_to_uid.insert(*fid, tid_str.clone());
                            if requested_fids.contains(fid) {
                                id_map.insert(format!("{fid}.db"), tid_str);
                            }
                        }
                    }
                }
            }
            if let Some(arr) = data.get("gids").and_then(|v| v.as_array()) {
                for (gid, thread_id_val) in g_slice.iter().zip(arr.iter()) {
                    if let Some(tid) = thread_id_val.as_str() {
                        let tid_str = crate::chat::canonical_group_id(tid);
                        if !tid_str.is_empty() {
                            id_map.insert(format!("group_{gid}.db"), tid_str);
                        }
                    }
                }
            }
        }
    }

    let my_uid = s.login.as_ref().map(|l| l.uin.clone()).unwrap_or_default();
    let my_name = s
        .login
        .as_ref()
        .map(|l| l.display_name.clone())
        .unwrap_or_else(|| "Tôi".into());

    let _batch_guard = SYNC_V2_BATCH_LOCK.lock().await;
    let total_imported = tokio::task::spawn_blocking(move || -> Result<usize> {
        let _temp_guard = temp_dir_guard;
        crate::chat::with_account_storage_lock(|| {
        let db_path = crate::store::db_path_for_account(&uin);
        let mut store = crate::store::MessageStore::open(&db_path)?;
        if crate::account_manager::is_safe_uin(&uin) {
            store.ensure_storage_owner(&uin)?;
        }
        let mut cached_threads = crate::chat::load_threads_cache_for(&uin);
        let mut pending_messages: Vec<crate::store::StoredMessage> = Vec::new();

        for (name, temp_db_path, file_fid, is_group_db) in &extracted_files {
            let Some(thread_id) = id_map.get(name).cloned() else {
                continue;
            };

            let has_cached = cached_threads.iter().any(|t| {
                t.id == thread_id
                    || (*is_group_db
                        && t.is_group
                        && crate::chat::canonical_group_id(&t.id) == thread_id)
            });
            if !thread_id.is_empty() && !has_cached {
                let short: String = thread_id.chars().take(8).collect();
                cached_threads.push(Thread {
                    id: thread_id.clone(),
                    name: format!("Hội thoại {short}"),
                    is_group: *is_group_db,
                    ..Default::default()
                });
            }

            let Ok(conn) = open_untrusted_v1_sqlite(temp_db_path) else {
                continue;
            };

            let Ok(mut stmt) = conn.prepare(
                "SELECT SenderId, CliMsgId, GlbMsgId, MsgStatus, MsgType, TimeStamp, MsgContent, BinNet \
                 FROM ChatContent ORDER BY TimeStamp ASC",
            ) else {
                continue;
            };

            let Ok(rows) = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<Vec<u8>>>(7)?,
                ))
            }) else {
                continue;
            };

            for r in rows.flatten() {
                let (
                    sender_id_num,
                    cli_msg_id,
                    glb_msg_id,
                    _status,
                    msg_type_num,
                    ts,
                    content_opt,
                    bin_net_opt,
                ) = r;
                let mapped_sender = fid_to_uid.get(&sender_id_num);
                let is_outgoing = mapped_sender
                    .is_some_and(|u| !my_uid.is_empty() && u == &my_uid)
                    || (!is_group_db
                        && file_fid.is_some_and(|f| sender_id_num > 0 && sender_id_num != f));
                let sender_id = if is_outgoing {
                    my_uid.clone()
                } else if let Some(u) = mapped_sender {
                    u.clone()
                } else if !is_group_db {
                    thread_id.clone()
                } else {
                    sender_id_num.to_string()
                };
                let sender_name = if is_outgoing {
                    my_name.clone()
                } else {
                    String::new()
                };

                let msg_id = if glb_msg_id > 0 {
                    glb_msg_id.to_string()
                } else {
                    cli_msg_id.to_string()
                };

                let mut normalized = crate::sync_proto::normalize_v1_chat_content(
                    msg_type_num,
                    content_opt.as_deref(),
                    bin_net_opt.as_deref(),
                    is_outgoing,
                );
                if cli_msg_id > 0 {
                    let mut meta = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(
                        &normalized.raw_json,
                    )
                    .unwrap_or_default();
                    meta.entry("cli_msg_id".to_owned())
                        .or_insert_with(|| serde_json::Value::String(cli_msg_id.to_string()));
                    if let Ok(json_str) = serde_json::to_string(&meta) {
                        normalized.raw_json = json_str;
                    }
                }

                pending_messages.push(crate::store::StoredMessage {
                    msg_id,
                    thread_id: thread_id.clone(),
                    sender_id,
                    sender_name,
                    text: normalized.text,
                    msg_type: normalized.msg_type,
                    ts,
                    is_outgoing,
                    raw_json: normalized.raw_json,
                });
            }
        }

        store.conn.execute_batch("BEGIN")?;
        let upsert_res = (|| -> Result<usize> {
            let mut imported = 0usize;
            for sm in &pending_messages {
                if store.upsert_message(sm)? {
                    imported += 1;
                }
            }
            Ok(imported)
        })();
        let total_imported = match upsert_res {
            Ok(imported) => {
                store.conn.execute_batch("COMMIT")?;
                imported
            }
            Err(err) => {
                let _ = store.conn.execute_batch("ROLLBACK");
                return Err(err);
            }
        };

        let _ = store.hydrate_threads(&mut cached_threads, 50);
        crate::chat::save_threads_cache_for(&uin, &cached_threads);
        Ok(total_imported)
        })
    })
    .await??;

    drop(_batch_guard);
    let _ = crate::chat::clean_sync(s, &pub_key_b64).await;
    clear_sync_keys();

    Ok(total_imported)
}

fn open_untrusted_v1_sqlite(path: &std::path::Path) -> rusqlite::Result<rusqlite::Connection> {
    let conn = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.execute_batch("PRAGMA trusted_schema = OFF; PRAGMA query_only = ON;")?;
    Ok(conn)
}

/// Maximum compressed size accepted for a Sync V2 batch download (`64 MiB`).
pub const MAX_SYNC_V2_COMPRESSED_BYTES: usize = 64 * 1024 * 1024;
/// Download timeout for Sync V2 batches (`60_000 ms`).
const SYNC_V2_DOWNLOAD_TIMEOUT: Duration = Duration::from_millis(60_000);
/// Maximum download attempts for a single Sync V2 batch URL.
const SYNC_V2_DOWNLOAD_MAX_RETRIES: usize = 3;
/// Retry backoff between transient Sync V2 download failures (`1_000 ms`).
const SYNC_V2_DOWNLOAD_RETRY_BACKOFF: Duration = Duration::from_millis(1_000);
/// Concurrency limit for parallel Sync V2 batch downloads.
static SYNC_V2_DOWNLOAD_SEM: std::sync::LazyLock<tokio::sync::Semaphore> =
    std::sync::LazyLock::new(|| tokio::sync::Semaphore::new(2));

#[derive(Clone, serde::Deserialize, serde::Serialize)]
pub struct SyncV2Keys {
    pub ik_pub: String,
    pub ik_priv: String,
    pub ek_pub: String,
    pub ek_priv: String,
}

impl fmt::Debug for SyncV2Keys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SyncV2Keys")
            .field("ik_pub", &self.ik_pub)
            .field("ik_priv", &"[REDACTED]")
            .field("ek_pub", &self.ek_pub)
            .field("ek_priv", &"[REDACTED]")
            .finish()
    }
}

impl Drop for SyncV2Keys {
    fn drop(&mut self) {
        self.ik_priv.zeroize();
        self.ek_priv.zeroize();
    }
}

impl ZeroizeOnDrop for SyncV2Keys {}

#[derive(Clone)]
struct SyncV2KeyPairs {
    ik: SyncCurveKeyPair,
    ek: SyncCurveKeyPair,
}

/// Active Sync V2 Curve25519 keypairs (private scalars are zeroized on drop).
static CURRENT_V2_KEYS: std::sync::Mutex<Option<SyncV2KeyPairs>> = std::sync::Mutex::new(None);

/// Generate pure-Rust Curve25519 Sync V2 keypairs for `uin`.
///
/// Persists the account's long-term identity key (`ik`) in `accounts/<uin>/sync_identity.json`
/// (byte-compatible with Zalo PC) and generates a fresh ephemeral key (`ek`) per sync session.
pub fn generate_sync_v2_keys_for(uin: &str) -> Result<SyncV2Keys> {
    let ik = load_or_create_identity_key(uin)?;
    let ek = SyncCurveKeyPair::generate()?;
    let keys = SyncV2Keys {
        ik_pub: ik.public_key_base64(),
        ik_priv: hex_encode(&ik.priv_key_32),
        ek_pub: ek.public_key_base64(),
        ek_priv: hex_encode(&ek.priv_key_32),
    };
    if let Ok(mut g) = CURRENT_V2_KEYS.lock() {
        *g = Some(SyncV2KeyPairs { ik, ek });
    }
    Ok(keys)
}

pub fn generate_sync_v2_keys() -> Result<SyncV2Keys> {
    let uin = crate::account_manager::active_uin();
    generate_sync_v2_keys_for(&uin)
}

fn hex_encode(bytes: &[u8]) -> String {
    const H: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(H[(b >> 4) as usize] as char);
        s.push(H[(b & 15) as usize] as char);
    }
    s
}

/// Load the persisted Curve25519 identity key from `accounts/<uin>/sync_identity.json`,
/// or generate and atomically save a new pure-Rust [`SyncCurveKeyPair`] if absent.
fn load_or_create_identity_key(uin: &str) -> Result<SyncCurveKeyPair> {
    use base64::Engine;
    let path = crate::account_manager::sync_identity_path_for(uin);
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut raw) = std::fs::read_to_string(&path) {
        let parsed = serde_json::from_str::<serde_json::Value>(&raw);
        raw.zeroize();
        if let Ok(v) = parsed {
            let dec = |k: &str| {
                v.get(k)
                    .and_then(|x| x.as_str())
                    .and_then(|s| base64::engine::general_purpose::STANDARD.decode(s).ok())
            };
            if let (Some(pubk), Some(mut privk)) = (dec("public_key"), dec("private_key")) {
                let kp_res = SyncCurveKeyPair::from_raw_parts(&pubk, &privk);
                privk.zeroize();
                if let Ok(kp) = kp_res {
                    crate::logger::log_sync("ik: dùng identity key đã lưu");
                    return Ok(kp);
                }
            }
        }
    }
    let kp = SyncCurveKeyPair::generate()?;
    let doc = serde_json::json!({
        "public_key": base64::engine::general_purpose::STANDARD.encode(kp.pub_key_33),
        "private_key": base64::engine::general_purpose::STANDARD.encode(kp.priv_key_32),
    });
    let text = Zeroizing::new(serde_json::to_string_pretty(&doc).unwrap_or_default());
    let _ = crate::data_dir::write_private_atomic(&path, text.as_bytes());
    crate::logger::log_sync("ik: đã gen identity key mới + lưu");
    Ok(kp)
}

/// Decoded Sync V2 metadata result (`session_id` and `sender_identity`).
#[derive(Debug, Default)]
pub struct SyncV2Meta {
    pub session_id: String,
    pub sender_identity: String,
}

/// Download a Sync V2 encrypted blob without acquiring `SYNC_V2_DOWNLOAD_SEM`.
///
/// Callers processing `batchType == 1` must acquire `SYNC_V2_DOWNLOAD_SEM` *after*
/// awaiting the session record; `batchType == 2` metadata calls this directly so
/// metadata delivery can never starve behind queued message batches.
async fn download_sync_v2_blob_uncapped(s: &Session, url: &str) -> Result<Vec<u8>> {
    let uin = s.login.as_ref().map(|l| l.uin.clone()).unwrap_or_default();
    let sek = s.zpw_sek.clone().unwrap_or_default();
    let cookie_hdr = format!("zpw_sek={sek}; zpw_uin={uin}");

    let mut last_err: Option<anyhow::Error> = None;
    for attempt in 0..SYNC_V2_DOWNLOAD_MAX_RETRIES {
        let req = s.build_trusted_download_request(url, SYNC_V2_DOWNLOAD_TIMEOUT)?;
        let resp = match req
            .header("Cookie", cookie_hdr.as_str())
            .header("User-Agent", "ZaloPC-win32-26.11.12")
            .send()
            .await
        {
            Ok(r) => r,
            Err(err) => {
                last_err = Some(err.into());
                if attempt + 1 < SYNC_V2_DOWNLOAD_MAX_RETRIES {
                    tokio::time::sleep(SYNC_V2_DOWNLOAD_RETRY_BACKOFF).await;
                    continue;
                }
                break;
            }
        };

        let status = resp.status();
        if !status.is_success() {
            let err = anyhow::anyhow!("failed to download v2 batch: HTTP {status}");
            if status.is_server_error() && attempt + 1 < SYNC_V2_DOWNLOAD_MAX_RETRIES {
                last_err = Some(err);
                tokio::time::sleep(SYNC_V2_DOWNLOAD_RETRY_BACKOFF).await;
                continue;
            }
            return Err(err);
        }

        if let Some(content_len) = resp.content_length() {
            if content_len > MAX_SYNC_V2_COMPRESSED_BYTES as u64 {
                anyhow::bail!(
                    "v2 batch exceeds maximum compressed size ({MAX_SYNC_V2_COMPRESSED_BYTES} bytes)"
                );
            }
        }

        let mut resp = resp;
        let mut bytes = Vec::new();
        let mut stream_failed = false;
        while let Some(chunk_res) = resp.chunk().await.transpose() {
            match chunk_res {
                Ok(chunk) => {
                    if bytes.len().saturating_add(chunk.len()) > MAX_SYNC_V2_COMPRESSED_BYTES {
                        anyhow::bail!(
                            "v2 batch exceeds maximum compressed size ({MAX_SYNC_V2_COMPRESSED_BYTES} bytes)"
                        );
                    }
                    bytes.extend_from_slice(&chunk);
                }
                Err(err) => {
                    last_err = Some(err.into());
                    stream_failed = true;
                    break;
                }
            }
        }
        if !stream_failed {
            return Ok(bytes);
        }
        if attempt + 1 < SYNC_V2_DOWNLOAD_MAX_RETRIES {
            tokio::time::sleep(SYNC_V2_DOWNLOAD_RETRY_BACKOFF).await;
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("failed to download v2 batch")))
}

/// Download and decrypt a Sync V2 `MetadataEmbedded` batch (`batchType == 2`) in pure Rust.
pub async fn import_sync_v2_meta(s: &Session, url: &str) -> Result<SyncV2Meta> {
    let (meta, _) = import_sync_v2_meta_for_session(s, None, url).await?;
    Ok(meta)
}

/// Download, decrypt, register [`Sync2SessionRecord`], and decode/persist any non-empty
/// embedded plaintext from a `batchType == 2` (`MetadataEmbedded`) blob inside `spawn_blocking`.
pub(crate) async fn import_sync_v2_meta_for_session(
    s: &Session,
    sync_id: Option<&str>,
    url: &str,
) -> Result<(SyncV2Meta, usize)> {
    let bytes = download_sync_v2_blob_uncapped(s, url).await?;
    let (ik, default_ek) = current_v2_keypairs()?;
    let ek = sync_id
        .and_then(|sid| {
            SyncSessionRegistry::global()
                .with_session(sid, |st| st.ephemeral_keypair().clone())
        })
        .unwrap_or(default_ek);

    let uin = s.login.as_ref().map(|l| l.uin.clone()).unwrap_or_default();
    let origin_uin = uin.clone();
    let origin_epoch = crate::account_manager::account_epoch();
    let origin_reset_gen = current_v2_session_generation();
    let origin_convs_gen = discovered_convs_generation();
    let my_name = s
        .login
        .as_ref()
        .map(|l| l.display_name.clone())
        .unwrap_or_else(|| "Tôi".into());
    let is_conv_session = sync_id.is_some_and(is_sync_v2_conv_session);
    let noise_map = snapshot_sync_v2_noise_map();

    let _batch_guard = SYNC_V2_BATCH_LOCK.lock().await;
    let (record, meta, imported, convs) = tokio::task::spawn_blocking(move || -> Result<_> {
        use base64::Engine;
        let frames = split_sync_v2_frames(&bytes)?;
        if frames.is_empty() {
            anyhow::bail!("metadata rỗng");
        }
        let mut last_record: Option<Sync2SessionRecord> = None;
        let mut last_sender_ik: Vec<u8> = Vec::new();
        let mut embedded_plaintexts: Vec<Vec<u8>> = Vec::new();

        for frame in frames {
            let (rec, plaintext, sender_ik) = decrypt_metadata_cipher_with_sender(frame, &ik, &ek)?;
            if !plaintext.is_empty() {
                embedded_plaintexts.push(plaintext);
            }
            last_record = Some(rec);
            last_sender_ik = sender_ik;
        }
        drop(bytes);
        let record = last_record.ok_or_else(|| anyhow::anyhow!("metadata rỗng"))?;
        let meta = SyncV2Meta {
            session_id: base64::engine::general_purpose::STANDARD.encode(record.session_id),
            sender_identity: base64::engine::general_purpose::STANDARD.encode(&last_sender_ik),
        };

        let mut imported = 0usize;
        let mut convs = Vec::new();
        if !embedded_plaintexts.is_empty() {
            let (n, decoded_convs) = decode_and_persist_sync_v2_plaintexts_blocking(
                &uin,
                &my_name,
                embedded_plaintexts,
                is_conv_session,
                &noise_map,
            )?;
            imported = n;
            convs = decoded_convs;
        }
        Ok((record, meta, imported, convs))
    })
    .await??;
    drop(_batch_guard);

    let encoded_record = Zeroizing::new(record.encode_proto());
    if let Some(sid) = sync_id {
        if publish_v2_session_if_current(
            &origin_uin,
            origin_epoch,
            origin_reset_gen,
            Some(sid),
            &encoded_record,
        ) {
            let _ = SyncSessionRegistry::global().with_session_mut(sid, |st| {
                if !st.step().already_released() {
                    st.set_session_record(record.clone());
                    if imported > 0 {
                        st.record_imported_messages(imported);
                    }
                }
            });
            if !convs.is_empty() {
                record_discovered_conversations(
                    sid,
                    origin_convs_gen,
                    &origin_uin,
                    origin_epoch,
                    convs,
                );
            }
        }
    } else if !publish_v2_session_if_current(
        &origin_uin,
        origin_epoch,
        origin_reset_gen,
        None,
        &encoded_record,
    ) {
        anyhow::bail!("sync V2 session record was not published; active account changed during import");
    }
    Ok((meta, imported))
}

pub fn current_v2_keys() -> Result<SyncV2Keys> {
    let (ik, ek) = current_v2_keypairs()?;
    Ok(SyncV2Keys {
        ik_pub: ik.public_key_base64(),
        ik_priv: hex_encode(&ik.priv_key_32),
        ek_pub: ek.public_key_base64(),
        ek_priv: hex_encode(&ek.priv_key_32),
    })
}

fn current_v2_keypairs() -> Result<(SyncCurveKeyPair, SyncCurveKeyPair)> {
    CURRENT_V2_KEYS
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .map(|k| (k.ik, k.ek))
        .ok_or_else(|| anyhow::anyhow!("chưa có khóa Sync V2 — gọi generate_sync_v2_keys trước"))
}

struct CurrentV2SessionSlot {
    generation: u64,
    record: Option<Zeroizing<Vec<u8>>>,
}

/// Session record của metadata gần nhất (raw bytes, giữ trong bộ nhớ), kèm generation chống race với reset.
static CURRENT_V2_SESSION: std::sync::Mutex<CurrentV2SessionSlot> =
    std::sync::Mutex::new(CurrentV2SessionSlot {
        generation: 0,
        record: None,
    });

/// Snapshot the current reset generation of [`CURRENT_V2_SESSION`] before async/blocking work.
pub fn current_v2_session_generation() -> u64 {
    CURRENT_V2_SESSION
        .lock()
        .map(|g| g.generation)
        .unwrap_or(0)
}

/// Returns `true` if a Sync V2 session record is currently published in memory.
pub fn has_current_v2_session() -> bool {
    CURRENT_V2_SESSION
        .lock()
        .map(|g| g.record.is_some())
        .unwrap_or(false)
}

/// Atomically validate reset generation, active account/epoch, and optional typed session
/// registration while holding [`CURRENT_V2_SESSION`] so `reset_for_account_switch()` cannot
/// interleave between validation and publication.
pub fn publish_v2_session_if_current(
    origin_uin: &str,
    origin_epoch: u64,
    origin_reset_gen: u64,
    sync_id: Option<&str>,
    session_record: &[u8],
) -> bool {
    let Ok(mut slot) = CURRENT_V2_SESSION.lock() else {
        return false;
    };
    if slot.generation != origin_reset_gen {
        return false;
    }
    let account_still_active = (origin_uin.is_empty()
        || crate::account_manager::active_uin() == origin_uin)
        && crate::account_manager::account_epoch() == origin_epoch;
    if !account_still_active {
        return false;
    }
    if let Some(sid) = sync_id {
        let session_active = SyncSessionRegistry::global()
            .with_session(sid, |st| !st.step().already_released())
            .unwrap_or(false);
        if !session_active {
            return false;
        }
    }
    slot.record = Some(Zeroizing::new(session_record.to_vec()));
    true
}

fn current_v2_session() -> Result<Zeroizing<Vec<u8>>> {
    CURRENT_V2_SESSION
        .lock()
        .ok()
        .and_then(|g| g.record.clone())
        .ok_or_else(|| anyhow::anyhow!("chưa giải mã metadata — gọi import_sync_v2_meta trước"))
}
/// Đăng ký session Sync V2 đã giải mã xong metadata, key theo sync_id của event.
/// Batch message chỉ được giải mã khi sync_id của nó đã có metadata — tránh
/// dùng nhầm session của phiên cũ (#116).
static SYNC_V2_SESSIONS: std::sync::Mutex<Vec<(String, String)>> =
    std::sync::Mutex::new(Vec::new());

struct SyncV2RunState {
    run_gen: u64,
    inflight: usize,
    imported_count: usize,
    dropped_count: usize,
}

static ACTIVE_V2_SYNC_ID: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
static SYNC_V2_RUN_STATE: std::sync::Mutex<SyncV2RunState> = std::sync::Mutex::new(SyncV2RunState {
    run_gen: 1,
    inflight: 0,
    imported_count: 0,
    dropped_count: 0,
});
static SYNC_V2_LAST_SEEN: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static PENDING_V2_BATCHES: std::sync::Mutex<Vec<(String, String, bool)>> =
    std::sync::Mutex::new(Vec::new());
static SYNC_V2_PENDING_LAST_AT_SECS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

pub struct SyncV2InflightGuard {
    run_gen: u64,
}

impl SyncV2InflightGuard {
    pub fn enter() -> Self {
        let run_gen = match SYNC_V2_RUN_STATE.lock() {
            Ok(mut st) => {
                st.inflight = st.inflight.saturating_add(1);
                st.run_gen
            }
            Err(_) => 0,
        };
        Self { run_gen }
    }

    /// Returns `true` while this guard still belongs to the active sync run generation.
    #[must_use]
    pub fn is_current_run(&self) -> bool {
        SYNC_V2_RUN_STATE
            .lock()
            .is_ok_and(|st| st.run_gen == self.run_gen)
    }

    /// Increment the committed message counter only if this guard still belongs to the active run.
    pub fn record_imported(&self, n: usize) -> usize {
        match SYNC_V2_RUN_STATE.lock() {
            Ok(mut st) => {
                if st.run_gen == self.run_gen {
                    st.imported_count = st.imported_count.saturating_add(n);
                }
                st.imported_count
            }
            Err(_) => 0,
        }
    }
}

impl Drop for SyncV2InflightGuard {
    fn drop(&mut self) {
        if let Ok(mut st) = SYNC_V2_RUN_STATE.lock() {
            if st.run_gen == self.run_gen {
                st.inflight = st.inflight.saturating_sub(1);
            }
        }
    }
}

pub fn mark_sync_v2_last_seen() {
    SYNC_V2_LAST_SEEN.store(true, Ordering::SeqCst);
}

pub fn is_sync_v2_last_seen() -> bool {
    SYNC_V2_LAST_SEEN.load(Ordering::SeqCst)
}

pub fn sync_v2_inflight_count() -> usize {
    SYNC_V2_RUN_STATE
        .lock()
        .map(|st| st.inflight)
        .unwrap_or(0)
}

pub fn reset_sync_v2_imported_count() {
    if let Ok(mut st) = SYNC_V2_RUN_STATE.lock() {
        st.run_gen = st.run_gen.saturating_add(1);
        st.inflight = 0;
        st.imported_count = 0;
        st.dropped_count = 0;
    }
    SYNC_V2_LAST_SEEN.store(false, Ordering::SeqCst);
    clear_pending_sync_v2_batches(None);
}

/// Queue an out-of-order Sync V2 message batch (`batchType=1`) waiting for `batchType=2` metadata.
pub fn enqueue_pending_sync_v2_batch(sync_id: &str, url: &str, is_last: bool) -> usize {
    let mut count = 0usize;
    if let Ok(mut q) = PENDING_V2_BATCHES.lock() {
        if q.len() >= 512 {
            let drop_n = q.len() - 511;
            q.drain(..drop_n);
        }
        if let Some(existing) = q.iter_mut().find(|(sid, u, _)| sid == sync_id && u == url) {
            if is_last {
                existing.2 = true;
            }
        } else {
            q.push((sync_id.to_string(), url.to_string(), is_last));
        }
        count = q.iter().filter(|(sid, _, _)| sid == sync_id).count();
    }
    if is_last {
        let now = u64::try_from(crate::login::unix_now()).unwrap_or(0);
        let _ = SYNC_V2_PENDING_LAST_AT_SECS.compare_exchange(
            0,
            now,
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
    }
    count
}

/// Drain all queued out-of-order message batches for `sync_id` in insertion order.
pub fn drain_pending_sync_v2_batches(sync_id: &str) -> Vec<(String, bool)> {
    let mut drained = Vec::new();
    let mut has_remaining_last = false;
    if let Ok(mut q) = PENDING_V2_BATCHES.lock() {
        let mut kept = Vec::with_capacity(q.len());
        for (sid, url, is_last) in q.drain(..) {
            if sid == sync_id {
                drained.push((url, is_last));
            } else {
                if is_last {
                    has_remaining_last = true;
                }
                kept.push((sid, url, is_last));
            }
        }
        *q = kept;
    }
    if !has_remaining_last {
        SYNC_V2_PENDING_LAST_AT_SECS.store(0, Ordering::SeqCst);
    }
    drained
}

/// Count how many out-of-order message batches are currently queued for `sync_id`.
pub fn pending_sync_v2_batch_count(sync_id: &str) -> usize {
    PENDING_V2_BATCHES
        .lock()
        .map(|q| q.iter().filter(|(sid, _, _)| sid == sync_id).count())
        .unwrap_or(0)
}

/// Elapsed seconds since a queued `is_last` Sync V2 batch arrived without metadata, if any.
pub fn pending_sync_v2_last_elapsed_secs() -> Option<u64> {
    let ts = SYNC_V2_PENDING_LAST_AT_SECS.load(Ordering::SeqCst);
    if ts == 0 {
        None
    } else {
        let now = u64::try_from(crate::login::unix_now()).unwrap_or(0);
        Some(now.saturating_sub(ts))
    }
}

/// Remove pending Sync V2 batches for `sync_id` (or all sessions when `None`).
pub fn clear_pending_sync_v2_batches(sync_id: Option<&str>) {
    let mut has_remaining_last = false;
    if let Ok(mut q) = PENDING_V2_BATCHES.lock() {
        match sync_id {
            Some(sid) => {
                q.retain(|(k, _, _)| k != sid);
                has_remaining_last = q.iter().any(|(_, _, is_last)| *is_last);
            }
            None => q.clear(),
        }
    }
    if !has_remaining_last {
        SYNC_V2_PENDING_LAST_AT_SECS.store(0, Ordering::SeqCst);
    }
}

pub fn add_sync_v2_imported_count(n: usize) -> usize {
    match SYNC_V2_RUN_STATE.lock() {
        Ok(mut st) => {
            st.imported_count = st.imported_count.saturating_add(n);
            st.imported_count
        }
        Err(_) => 0,
    }
}

pub fn sync_v2_imported_count() -> usize {
    SYNC_V2_RUN_STATE
        .lock()
        .map(|st| st.imported_count)
        .unwrap_or(0)
}

/// Count a Sync V2 batch dropped because its account activation or sync id went stale.
pub fn record_dropped_sync_v2_batch() -> usize {
    match SYNC_V2_RUN_STATE.lock() {
        Ok(mut st) => {
            st.dropped_count = st.dropped_count.saturating_add(1);
            st.dropped_count
        }
        Err(_) => 0,
    }
}

/// Batches dropped as stale since the last account switch.
pub fn sync_v2_dropped_count() -> usize {
    SYNC_V2_RUN_STATE
        .lock()
        .map(|st| st.dropped_count)
        .unwrap_or(0)
}

pub fn set_active_v2_sync_id(sync_id: Option<String>) {
    if let Ok(mut guard) = ACTIVE_V2_SYNC_ID.lock() {
        *guard = sync_id;
    }
}

pub fn active_v2_sync_id() -> Option<String> {
    ACTIVE_V2_SYNC_ID.lock().ok().and_then(|g| g.clone())
}

static SYNC_V2_BATCH_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

static PROCESSED_SYNC_V2_URLS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

static PROCESSED_BACKUP_URLS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

static NOISED_TO_THREAD_ID: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, (String, bool)>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

static SYNC_V2_NOISE_MAP: std::sync::LazyLock<std::sync::Mutex<ZNoiseIdMap>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(ZNoiseIdMap::default()));

static SYNC_V2_CONV_SESSION_IDS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashSet<String>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

static SYNC_V2_DISCOVERED_CONVS: std::sync::LazyLock<
    std::sync::Mutex<(u64, std::collections::HashMap<String, Vec<Sync2ConversationRecord>>)>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new((0, std::collections::HashMap::new())));

static PENDING_SYNC_MEDIA_ACTIONS: std::sync::LazyLock<
    std::sync::Mutex<Vec<serde_json::Value>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(Vec::new()));

/// Queue a media sync action for post-sync submission via `/api/sync_action/media` (`16213`).
pub fn queue_sync_media_action(action: serde_json::Value) {
    if let Ok(mut list) = PENDING_SYNC_MEDIA_ACTIONS.lock() {
        if list.len() < 512 {
            list.push(action);
        }
    }
}

/// Drain all queued post-sync media actions for submission.
pub fn drain_sync_media_actions() -> Vec<serde_json::Value> {
    PENDING_SYNC_MEDIA_ACTIONS
        .lock()
        .map(|mut list| std::mem::take(&mut *list))
        .unwrap_or_default()
}

fn mark_sync_v2_conv_session(sync_id: &str) {
    if let Ok(mut set) = SYNC_V2_CONV_SESSION_IDS.lock() {
        set.insert(sync_id.to_string());
    }
}

fn clear_sync_v2_conv_session(sync_id: &str) {
    if let Ok(mut set) = SYNC_V2_CONV_SESSION_IDS.lock() {
        set.remove(sync_id);
    }
}

fn is_sync_v2_conv_session(sync_id: &str) -> bool {
    SYNC_V2_CONV_SESSION_IDS
        .lock()
        .map(|set| set.contains(sync_id))
        .unwrap_or(false)
}

fn discovered_convs_generation() -> u64 {
    SYNC_V2_DISCOVERED_CONVS
        .lock()
        .map(|state| state.0)
        .unwrap_or(0)
}

fn record_discovered_conversations(
    sync_id: &str,
    origin_convs_gen: u64,
    origin_uin: &str,
    origin_epoch: u64,
    convs: Vec<Sync2ConversationRecord>,
) {
    if convs.is_empty() {
        return;
    }
    if let Ok(mut state) = SYNC_V2_DISCOVERED_CONVS.lock() {
        if state.0 != origin_convs_gen {
            return;
        }
        let account_still_active = (origin_uin.is_empty()
            || crate::account_manager::active_uin() == origin_uin)
            && crate::account_manager::account_epoch() == origin_epoch;
        if !account_still_active {
            return;
        }
        state.1.entry(sync_id.to_string()).or_default().extend(convs);
    }
}

fn take_discovered_conversations(sync_id: &str) -> Vec<Sync2ConversationRecord> {
    SYNC_V2_DISCOVERED_CONVS
        .lock()
        .map(|mut state| state.1.remove(sync_id).unwrap_or_default())
        .unwrap_or_default()
}

fn snapshot_sync_v2_noise_map() -> ZNoiseIdMap {
    SYNC_V2_NOISE_MAP
        .lock()
        .map(|m| m.clone())
        .unwrap_or_default()
}

fn merge_sync_v2_noise_map(other: &ZNoiseIdMap) {
    if let Ok(mut map) = SYNC_V2_NOISE_MAP.lock() {
        for (local, global) in &other.local_to_global {
            map.insert_pair(local, global);
        }
        for (global, local) in &other.global_to_local {
            map.insert_pair(local, global);
        }
    }
}

/// Xóa toàn bộ state/key đồng bộ điện thoại trong bộ nhớ khi chuyển/đăng xuất tài khoản.
/// Returns committed Sync V2 phone imports for the current run, or `0` on `CloudOnly`
/// (`send_phone_prompt == false`) runs so previous prompted-run counts are never reported.
pub fn committed_phone_imports_for_run(send_phone_prompt: bool) -> usize {
    if send_phone_prompt {
        sync_v2_imported_count()
    } else {
        0
    }
}

pub fn reset_for_account_switch() {
    PHONE_SYNC_CANCEL.store(true, Ordering::SeqCst);
    {
        let mut ctrl = PHONE_SYNC_CONTROL
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        ctrl.active = None;
        PHONE_SYNC_IS_MANUAL.store(false, Ordering::SeqCst);
        PHONE_SYNC_RUNNING.store(false, Ordering::SeqCst);
    }
    let _ = crate::socket::clear_pending_sync_ack_waiters();
    SyncSessionRegistry::global().reset_for_account_switch();
    set_latest_mobile_temp_key("");
    set_last_mobile_sync_status(None);
    set_last_phone_sync_error(None);
    clear_sync_keys();
    if let Ok(mut g) = CURRENT_V2_KEYS.lock() {
        *g = None;
    }
    if let Ok(mut g) = CURRENT_V2_SESSION.lock() {
        g.generation = g.generation.wrapping_add(1);
        g.record = None;
    }
    if let Ok(mut m) = SYNC_V2_SESSIONS.lock() {
        m.clear();
    }
    clear_pending_sync_v2_batches(None);
    set_active_v2_sync_id(None);
    reset_sync_v2_imported_count();
    if let Ok(mut m) = NOISED_TO_THREAD_ID.lock() {
        m.clear();
    }
    if let Ok(mut m) = SYNC_V2_NOISE_MAP.lock() {
        *m = ZNoiseIdMap::default();
    }
    if let Ok(mut set) = SYNC_V2_CONV_SESSION_IDS.lock() {
        set.clear();
    }
    if let Ok(mut state) = SYNC_V2_DISCOVERED_CONVS.lock() {
        state.0 = state.0.wrapping_add(1);
        state.1.clear();
    }
    if let Ok(mut list) = PENDING_SYNC_MEDIA_ACTIONS.lock() {
        list.clear();
    }
    if let Ok(mut s) = PROCESSED_SYNC_V2_URLS.lock() {
        s.clear();
    }
    if let Ok(mut s) = PROCESSED_BACKUP_URLS.lock() {
        s.clear();
    }
}

/// Kiểm tra + đánh dấu URL gói backup V1 đã tải/giải mã chưa (chống trùng giữa WS và `lp_control`).
pub fn mark_backup_url_seen(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return false;
    }
    if let Ok(mut set) = PROCESSED_BACKUP_URLS.lock() {
        if set.len() > 256 {
            set.clear();
        }
        return set.insert(trimmed.to_string());
    }
    true
}

pub fn sync_v2_batch_lock() -> &'static tokio::sync::Mutex<()> {
    &SYNC_V2_BATCH_LOCK
}

/// Ghi nhận ánh xạ `noised_id` <-> `real_thread_id` trả về từ `/api/znoise` hoặc `getprofiles/v2`.
pub fn record_sync_v2_partition_map(entries: &[(String, String, bool)]) {
    if let Ok(mut map) = NOISED_TO_THREAD_ID.lock() {
        for (noised_id, real_id, is_group) in entries {
            let nid = noised_id.trim();
            let rid = real_id.trim();
            if nid.is_empty() || rid.is_empty() {
                continue;
            }
            let prefix = if *is_group { "group/" } else { "oneone/" };
            map.insert(nid.to_string(), (rid.to_string(), *is_group));
            map.insert(format!("{prefix}{nid}"), (rid.to_string(), *is_group));
        }
    }
    if let Ok(mut nmap) = SYNC_V2_NOISE_MAP.lock() {
        for (noised_id, real_id, is_group) in entries {
            let nid = noised_id.trim();
            let rid = real_id.trim();
            if nid.is_empty() || rid.is_empty() {
                continue;
            }
            let local = if *is_group {
                chat::group_wire_id(rid)
            } else {
                rid.to_string()
            };
            let global = if *is_group {
                chat::group_wire_id(nid)
            } else {
                nid.to_string()
            };
            nmap.insert_pair(&local, &global);
            nmap.insert_pair(rid, nid);
        }
    }
}

/// Ánh xạ `part.id` (`oneone/<noised_id>`, `group/<noised_id>`, hoặc `<noised_id>`)
/// về `(real_thread_id, is_group_hint)`.
pub fn map_sync_v2_partition_id(raw_part_id: &str) -> (String, Option<bool>) {
    let trimmed = raw_part_id.trim();
    let is_group_hint = if trimmed.starts_with("group/") {
        Some(true)
    } else if trimmed.starts_with("oneone/") {
        Some(false)
    } else {
        None
    };
    let bare = trimmed
        .strip_prefix("group/")
        .or_else(|| trimmed.strip_prefix("oneone/"))
        .unwrap_or(trimmed);
    if let Ok(map) = NOISED_TO_THREAD_ID.lock() {
        if let Some((real_id, is_grp)) = map.get(trimmed).or_else(|| map.get(bare)) {
            return (real_id.clone(), Some(*is_grp));
        }
    }
    (bare.to_string(), is_group_hint)
}

/// Kiểm tra + đánh dấu `(sync_id, batch_type, url)` đã xử lý chưa (tránh xử lý
/// trùng giữa WebSocket và `lp_ctl`, vốn sẽ làm hỏng ratchet giải mã).
pub fn mark_sync_v2_batch_seen(sync_id: &str, batch_type: u8, url: &str) -> bool {
    let key = format!("{sync_id}:{batch_type}:{url}");
    if let Ok(mut set) = PROCESSED_SYNC_V2_URLS.lock() {
        if set.len() > 2048 {
            set.clear();
        }
        return set.insert(key);
    }
    true
}

/// Record a stale `sync_id` as already disposed so `cmd 591` (`OutDated`) is sent at most once
/// per outdated session instead of once per replayed batch.
pub fn mark_stale_sync_v2_disposed(sync_id: &str) -> bool {
    // Reuses PROCESSED_SYNC_V2_URLS under a distinct prefix to keep lock count bounded.
    let key = format!("disposed:{sync_id}");
    if let Ok(mut set) = PROCESSED_SYNC_V2_URLS.lock() {
        if set.len() > 2048 {
            set.clear();
        }
        return set.insert(key);
    }
    true
}

pub fn record_sync_v2_session(sync_id: &str, session_id: &str) {
    if let Ok(mut m) = SYNC_V2_SESSIONS.lock() {
        m.retain(|(k, _)| k != sync_id);
        m.push((sync_id.to_string(), session_id.to_string()));
    }
    SYNC_V2_PENDING_LAST_AT_SECS.store(0, Ordering::SeqCst);
}

pub fn has_sync_v2_session(sync_id: &str) -> bool {
    SYNC_V2_SESSIONS
        .lock()
        .map(|m| m.iter().any(|(k, _)| k == sync_id))
        .unwrap_or(false)
}

pub fn remove_sync_v2_session(sync_id: &str) {
    if let Ok(mut m) = SYNC_V2_SESSIONS.lock() {
        m.retain(|(k, _)| k != sync_id);
    }
    clear_pending_sync_v2_batches(Some(sync_id));
}


/// Decompress, decode (`Sync2.Conversation.SyncChunk` or `Sync2.Message.SyncChunk`), normalize,
/// and persist decrypted Sync V2 plaintext chunks inside a blocking worker thread using a single
/// SQLite `conn.transaction()` scoped to the captured `uin`.
fn decode_and_persist_sync_v2_plaintexts_blocking(
    uin: &str,
    my_name: &str,
    plaintext_chunks: Vec<Vec<u8>>,
    is_conv_session: bool,
    noise_map: &ZNoiseIdMap,
) -> Result<(usize, Vec<Sync2ConversationRecord>)> {
    let mut parts: Vec<u8> = Vec::new();
    for chunk in plaintext_chunks {
        if chunk.is_empty() {
            continue;
        }
        let remaining = MAX_SYNC_PAYLOAD_DECOMPRESSED_BYTES.saturating_sub(parts.len());
        let unpacked = try_decompress_sync_payload_owned_with_limit(chunk, remaining)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        if parts.len().saturating_add(unpacked.len()) > MAX_SYNC_PAYLOAD_DECOMPRESSED_BYTES {
            anyhow::bail!(
                "tổng dung lượng payload sync vượt quá giới hạn ({MAX_SYNC_PAYLOAD_DECOMPRESSED_BYTES} bytes)"
            );
        }
        if parts.is_empty() {
            parts = unpacked;
        } else {
            parts.extend_from_slice(&unpacked);
        }
    }
    if parts.is_empty() {
        return Ok((0, Vec::new()));
    }
    let decompressed =
        try_decompress_sync_payload_owned_with_limit(parts, MAX_SYNC_PAYLOAD_DECOMPRESSED_BYTES)
            .map_err(|e| anyhow::anyhow!("{e}"))?;

    if is_conv_session {
        let conv_chunk = decode_sync2_conversation_chunk(&decompressed)
            .map_err(|e| anyhow::anyhow!("decode conversation chunk failed: {e}"))?;
        return Ok((0, conv_chunk.conversations));
    }

    let msg_chunk = decode_sync2_message_chunk(&decompressed).map_err(|e| {
        anyhow::anyhow!(
            "payload sync hỏng ({} bytes sau giải mã, parse thất bại: {e})",
            decompressed.len()
        )
    })?;
    drop(decompressed);

    chat::with_account_storage_lock(|| -> Result<(usize, Vec<Sync2ConversationRecord>)> {
    let db_path = store::db_path_for_account(uin);
    let mut store = MessageStore::open(&db_path)?;
    if crate::account_manager::is_safe_uin(uin) {
        store.ensure_storage_owner(uin)?;
    }
    let mut cached_threads = chat::load_threads_cache_for(uin);
    let mut stored_threads: Vec<StoredThread> = Vec::new();
    let mut all_messages: Vec<StoredMessage> = Vec::new();

    // Consume the decoded chunk so each partition's wire records are freed right
    // after its normalized copies are built, instead of holding the whole chunk.
    for part in msg_chunk.partitions {
        let (thread_id, is_group) = match parse_partition_conv_id(&part.id, noise_map) {
            Some(resolved) => resolved,
            None => {
                let (mapped_id, mapped_grp) = map_sync_v2_partition_id(&part.id);
                if mapped_id.is_empty() || is_global_noised_id(&mapped_id) {
                    crate::logger::log_sync(&format!(
                        "v2_drop_unresolved_partition part={}",
                        part.id
                    ));
                    continue;
                }
                let is_grp = mapped_grp.unwrap_or(false);
                (chat::canonical_thread_id(&mapped_id, is_grp), is_grp)
            }
        };

        let cached_matches = |t: &Thread| {
            t.id == thread_id
                || (is_group && t.is_group && chat::canonical_group_id(&t.id) == thread_id)
        };
        if !thread_id.is_empty() && !cached_threads.iter().any(cached_matches) {
            let short: String = thread_id.chars().take(8).collect();
            cached_threads.push(Thread {
                id: thread_id.clone(),
                name: format!("Hội thoại {short}"),
                is_group,
                ..Default::default()
            });
        }

        let peer_thread_name = cached_threads
            .iter()
            .find(|t| cached_matches(t) && !t.is_group)
            .map(|t| t.name.trim().to_owned())
            .filter(|name| {
                !name.is_empty() && !chat::is_placeholder_thread_name(name, &thread_id)
            })
            .unwrap_or_default();

        let mut decoded_batch: Vec<(StoredMessage, u64)> = Vec::with_capacity(part.messages.len());
        let mut max_ts: i64 = 0;
        for rec in &part.messages {
            if let Some(sm) = sync2_message_to_stored_message(
                rec,
                &part.id,
                uin,
                my_name,
                &peer_thread_name,
                noise_map,
            ) {
                if sm.ts > max_ts {
                    max_ts = sm.ts;
                }
                decoded_batch.push((sm, rec.client_id));
            }
        }

        let cached_ref = cached_threads.iter().find(|t| cached_matches(t));
        backfill_sync2_partition_quotes(&mut decoded_batch, cached_ref);

        if !decoded_batch.is_empty() {
            let t_name = cached_threads
                .iter()
                .find(|t| cached_matches(t))
                .map(|t| t.name.clone())
                .unwrap_or_else(|| {
                    let short: String = thread_id.chars().take(8).collect();
                    format!("Hội thoại {short}")
                });
            stored_threads.push(StoredThread {
                thread_id: thread_id.clone(),
                name: t_name,
                is_group,
                last_ts: max_ts,
                ..Default::default()
            });
            all_messages.extend(decoded_batch.into_iter().map(|(sm, _)| sm));
        }

        crate::logger::log_sync(&format!(
            "v2_part part={} -> tid={} msgs={}",
            part.id,
            thread_id,
            part.messages.len()
        ));
    }

    let imported = if all_messages.is_empty() && stored_threads.is_empty() {
        0
    } else {
        store.upsert_sync_batch(&stored_threads, &all_messages)?
    };
    let _ = store.hydrate_thread_summaries(&mut cached_threads);
    chat::save_threads_cache_for(uin, &cached_threads);
    Ok((imported, Vec::new()))
    })
}

/// Download, decrypt, decompress, normalize, and persist a Sync V2 message batch (`batchType == 1`).
pub async fn import_sync_v2_messages(s: &Session, url: &str, is_last: bool) -> Result<usize> {
    import_sync_v2_messages_inner(s, url, None, is_last).await
}

/// Whether a Sync V2 batch still matches its captured account activation and active sync id.
fn sync_batch_scope_is_current(
    scope: &crate::scheduler::ScheduledDispatchScope,
    session: &Session,
    sync_id: Option<&str>,
) -> bool {
    scope.matches_session(session)
        && sync_id.is_none_or(|sid| active_v2_sync_id().as_deref() == Some(sid))
}

/// Download and decrypt a Sync V2 message batch (`batchType == 1`) inside `tokio::task::spawn_blocking`,
/// awaiting `SyncSessionRegistry::wait_for_session_record` (`60 s`) if metadata arrived out-of-order.
pub(crate) async fn import_sync_v2_messages_inner(
    s: &Session,
    url: &str,
    sync_id: Option<&str>,
    is_last: bool,
) -> Result<usize> {
    let scope = crate::scheduler::ScheduledDispatchScope::capture();
    let session_record = if let Some(sid) = sync_id {
        if SyncSessionRegistry::global()
            .with_session(sid, |_| ())
            .is_some()
        {
            SyncSessionRegistry::global()
                .wait_for_session_record(sid)
                .await
                .map_err(|reason| anyhow::anyhow!("{}", format_sync_failure_reason(&reason)))?
        } else {
            Sync2SessionRecord::decode_proto(&current_v2_session()?)?
        }
    } else {
        Sync2SessionRecord::decode_proto(&current_v2_session()?)?
    };

    if !sync_batch_scope_is_current(&scope, s, sync_id) {
        record_dropped_sync_v2_batch();
        crate::logger::log_sync(&format!(
            "bỏ sync v2 batch: tài khoản hoặc phiên đồng bộ đã đổi (dropped={})",
            sync_v2_dropped_count()
        ));
        return Ok(0);
    }

    let _dl_permit = SYNC_V2_DOWNLOAD_SEM
        .acquire()
        .await
        .map_err(|_| anyhow::anyhow!("sync v2 download semaphore closed"))?;
    let bytes = download_sync_v2_blob_uncapped(s, url).await?;
    if !sync_batch_scope_is_current(&scope, s, sync_id) {
        record_dropped_sync_v2_batch();
        crate::logger::log_sync(&format!(
            "bỏ sync v2 batch sau khi tải: tài khoản hoặc phiên đồng bộ đã đổi (dropped={})",
            sync_v2_dropped_count()
        ));
        return Ok(0);
    }
    let uin = s.login.as_ref().map(|l| l.uin.clone()).unwrap_or_default();
    let origin_uin = uin.clone();
    let origin_epoch = crate::account_manager::account_epoch();
    let origin_convs_gen = discovered_convs_generation();
    let my_name = s
        .login
        .as_ref()
        .map(|l| l.display_name.clone())
        .unwrap_or_else(|| "Tôi".into());
    let is_conv_session = sync_id.is_some_and(is_sync_v2_conv_session);
    let noise_map = snapshot_sync_v2_noise_map();

    let _batch_guard = SYNC_V2_BATCH_LOCK.lock().await;
    let scope_for_persist = scope.clone();
    let (imported, convs) = tokio::task::spawn_blocking(move || -> Result<_> {
        let frames = split_sync_v2_frames(&bytes)?;
        if frames.is_empty() {
            anyhow::bail!("gói sync rỗng (không có frame nào)");
        }
        let mut plaintexts: Vec<Vec<u8>> = Vec::with_capacity(frames.len());
        for frame in frames {
            let plaintext = decrypt_message_cipher(frame, &session_record)?;
            if plaintext.is_empty() {
                anyhow::bail!("giải mã sync trả về rỗng (payload lỗi)");
            }
            plaintexts.push(plaintext);
        }
        drop(bytes);
        match crate::thread_script::with_current_data_scope(&scope_for_persist, || {
            decode_and_persist_sync_v2_plaintexts_blocking(
                &uin,
                &my_name,
                plaintexts,
                is_conv_session,
                &noise_map,
            )
        }) {
            Some(result) => result,
            None => {
                record_dropped_sync_v2_batch();
                Ok((0, Vec::new()))
            }
        }
    })
    .await??;
    drop(_batch_guard);
    drop(_dl_permit);

    if let Some(sid) = sync_id {
        if !convs.is_empty() {
            record_discovered_conversations(
                sid,
                origin_convs_gen,
                &origin_uin,
                origin_epoch,
                convs,
            );
        }
        if imported > 0 {
            let _ = SyncSessionRegistry::global()
                .with_session_mut(sid, |st| st.record_imported_messages(imported));
        }
    }
    let _ = is_last;
    Ok(imported)
}
