use super::*;

pub(super) static KNOWN_THREADS: std::sync::Mutex<(String, u64, Vec<(String, String, bool)>)> =
    std::sync::Mutex::new((String::new(), 0, Vec::new()));

pub(super) static VANISH_THREADS: std::sync::Mutex<(String, u64, Vec<String>)> =
    std::sync::Mutex::new((String::new(), 0, Vec::new()));

/// Roster freshness resync cadence, counted in ticks of the existing 1.2 s poll
/// ticker (~10 minutes). A daemon-performed friend/group mutation marks the
/// roster dirty and resyncs on the next tick, so the daemon stays the only
/// roster sync owner in two-process mode.
const ROSTER_SYNC_EVERY_TICKS: u32 = 500;

/// Set when a friend/group mutation completed and the roster cache must resync.
static ROSTER_DIRTY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Guards against overlapping roster resyncs (one diff writer at a time).
static ROSTER_SYNC_RUNNING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Mark the roster cache stale after a daemon-performed friend/group mutation.
fn mark_roster_dirty() {
    ROSTER_DIRTY.store(true, std::sync::atomic::Ordering::Release);
}

/// Coalesces interrupt-driven message polls: at most one poll runs at a time,
/// and any request that arrives mid-poll runs exactly once more afterwards
/// instead of being dropped.
#[derive(Debug, Default)]
pub(crate) struct PollGate {
    in_flight: bool,
    pending: bool,
}

impl PollGate {
    /// Ask to run a poll. Returns true when the caller should start one now;
    /// false when a poll is already running (the request is remembered).
    pub(crate) fn begin(&mut self) -> bool {
        if self.in_flight {
            self.pending = true;
            false
        } else {
            self.in_flight = true;
            true
        }
    }

    /// A poll ended. Returns true when a request arrived meanwhile and one
    /// more poll should start.
    pub(crate) fn finish(&mut self) -> bool {
        self.in_flight = false;
        std::mem::take(&mut self.pending)
    }
}

/// Serializes [`PollGate`] across the poll task and the interrupt sources.
static POLL_GATE: std::sync::Mutex<PollGate> = std::sync::Mutex::new(PollGate {
    in_flight: false,
    pending: false,
});

/// Tick interval of the message timer is 1.2 s; while the WebSocket is
/// connected it carries the interrupts, so a poll every 25 ticks (30 s) is a
/// safety net for a silently dead socket, not the sync path.
const WS_SAFETY_POLL_TICKS: u32 = 25;

/// Ask for a message poll now, coalesced with a poll already running: the
/// request is kept and runs once more when the current poll finishes.
fn request_message_poll() {
    let known_entry = KNOWN_THREADS.lock().map(|k| k.clone()).ok();
    let Some((account_uin, epoch, known_threads)) = known_entry else {
        return;
    };
    if !crate::account_manager::is_safe_uin(&account_uin)
        || account_uin != crate::account_manager::active_uin()
        || epoch != crate::account_manager::account_epoch()
    {
        return;
    }
    if let Some(tx) = WORKER_TX.get() {
        let _ = tx.send(WorkerCmd::PollMessages {
            account_uin,
            epoch,
            known_threads,
        });
    }
}

/// Release the gate after one poll and chain the coalesced follow-up request.
fn finish_message_poll() {
    let follow_up = POLL_GATE
        .lock()
        .map(|mut gate| gate.finish())
        .unwrap_or(false);
    if follow_up {
        request_message_poll();
    }
}

/// Terminal payload of one in-chat thread search (`WorkerCmd::SearchThreadMessages`).
///
/// The worker delivers it as [`GuiEvent::ThreadSearchResults`]; the GUI event
/// handler parks it in this slot and the workspace polls it while a search is
/// pending. The critical section only clones a small result struct and never
/// spans an await or any I/O (Tier 4 lock rationale,
/// `docs/standards/concurrency-and-locking.md`).
#[derive(Clone, Debug)]
pub(crate) struct ThreadSearchResult {
    pub thread_id: String,
    pub query: String,
    pub request_id: u64,
    pub match_ids: Vec<String>,
    pub truncated: bool,
    pub error: Option<String>,
}

static THREAD_SEARCH_LATEST: std::sync::Mutex<Option<ThreadSearchResult>> =
    std::sync::Mutex::new(None);

/// Record the newest thread-search result for the workspace poll.
pub(crate) fn record_thread_search_result(result: ThreadSearchResult) {
    let mut slot = THREAD_SEARCH_LATEST
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *slot = Some(result);
}

/// Peek at the newest thread-search result without consuming it; the
/// workspace deduplicates by `request_id`.
pub(crate) fn latest_thread_search_result() -> Option<ThreadSearchResult> {
    THREAD_SEARCH_LATEST
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

static RECEIVE_BETA_UPDATES: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub(crate) fn set_receive_beta_updates(enabled: bool) {
    RECEIVE_BETA_UPDATES.store(enabled, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn receive_beta_updates() -> bool {
    RECEIVE_BETA_UPDATES.load(std::sync::atomic::Ordering::Relaxed)
}

/// Id -> position index for a thread list, so repeated merges are O(1)
/// lookups instead of a linear scan per incoming thread. The first
/// occurrence of an id wins, matching `iter_mut().find(|t| t.id == id)`.
#[derive(Default)]
struct ThreadPositions {
    by_id: std::collections::HashMap<String, usize>,
}

impl ThreadPositions {
    fn from_list(list: &[Thread]) -> Self {
        let mut by_id = std::collections::HashMap::with_capacity(list.len());
        for (idx, thread) in list.iter().enumerate() {
            by_id.entry(thread.id.clone()).or_insert(idx);
        }
        Self { by_id }
    }

    fn get(&self, id: &str) -> Option<usize> {
        self.by_id.get(id).copied()
    }

    fn push(&mut self, list: &mut Vec<Thread>, thread: Thread) {
        let idx = list.len();
        self.by_id.entry(thread.id.clone()).or_insert(idx);
        list.push(thread);
    }
}

/// True when `s` belongs to the currently active account in `account_manager::active_uin()`.
pub(super) fn session_matches_active(s: &Session) -> bool {
    let uin = s.login.as_ref().map(|l| l.uin.as_str()).unwrap_or_default();
    !uin.is_empty() && uin == crate::account_manager::active_uin()
}

/// Vietnamese explanation shown when a saved account's stored session was
/// already refused by the server (#21): the switch still lands on that
/// account, but only a QR login can revive it. Falls back to the uin when the
/// profile has no display name.
fn expired_saved_session_message(uin: &str, name: &str) -> String {
    let label = if name.trim().is_empty() { uin } else { name };
    format!("Phiên đã lưu của tài khoản {label} đã hết hạn, cần đăng nhập lại bằng QR")
}

/// Download, decrypt, and import a single Sync V2 message batch (`batchType == 1`),
/// releasing `inflight` before emitting UI updates.
async fn process_sync_v2_msg_batch(
    s: &Session,
    uin: &str,
    sync_id: &str,
    url: &str,
    is_last: bool,
    gui_tx: &GuiTx,
    ctx: &egui::Context,
    inflight: Option<crate::history_sync::SyncV2InflightGuard>,
) {
    let scope = crate::scheduler::ScheduledDispatchScope::capture();
    let note = "📥 Đang tải và giải mã gói tin nhắn từ điện thoại…".to_string();
    if session_matches_active(s) {
        let _ = gui_tx.send(GuiEvent::StatusUpdate(note));
        ctx.request_repaint();
    }

    crate::logger::log_sync(&format!("batch msg về: sync={} last={}", sync_id, is_last));
    match crate::history_sync::import_sync_v2_messages_inner(s, url, Some(sync_id), is_last).await {
        Ok(count) => {
            if !scope.matches_session(s) {
                drop(inflight);
                ctx.request_repaint();
                return;
            }
            let total = inflight.as_ref().map_or_else(
                || crate::history_sync::add_sync_v2_imported_count(count),
                |g| g.record_imported(count),
            );
            crate::logger::log_sync(&format!(
                "msg OK: sync={} count={} total={} last={}",
                sync_id, count, total, is_last
            ));
            if is_last {
                crate::history_sync::mark_sync_v2_last_seen();
            }
            drop(inflight);
            let fin = format!(
                "📥 Đã giải mã {total} tin nhắn (+{count} tin) từ điện thoại…"
            );
            if session_matches_active(s) {
                let epoch = crate::account_manager::account_epoch();
                let _ = gui_tx.send(GuiEvent::StatusUpdate(fin));
                let updated = load_hydrated_threads_for_account(uin, 50);
                if session_matches_activation(s, uin, epoch) {
                    let _ = gui_tx.send(GuiEvent::SyncThreadsUpdated {
                        account: uin.to_string(),
                        epoch,
                        threads: updated,
                    });
                }
            }
        }
        Err(e) => {
            let err_str = e.to_string();
            let err_lower = err_str.to_lowercase();
            let reason = if err_lower.contains("metadata")
                || err_lower.contains("session record")
                || err_lower.contains("khóa phiên")
            {
                crate::sync_state::SyncFailureReason::SessionRecordTimeout
            } else if err_lower.contains("http")
                || err_lower.contains("timeout")
                || err_lower.contains("tải")
                || err_lower.contains("connect")
                || err_lower.contains("dns")
            {
                crate::sync_state::SyncFailureReason::BatchTimeout
            } else {
                crate::sync_state::SyncFailureReason::CryptoError
            };
            let _ = crate::sync_state::SyncSessionRegistry::global().with_session_mut(
                sync_id,
                |st| {
                    st.record_batch_import_failure(reason);
                },
            );
            drop(inflight);
            crate::logger::log_sync(&format!("msg FAIL: sync={} err={}", sync_id, err_str));
            let err = format!("⚠️ Lỗi giải mã tin nhắn Sync v2 ({sync_id}): {err_str}");
            if session_matches_active(s) {
                let _ = gui_tx.send(GuiEvent::StatusUpdate(err));
            }
        }
    }
    ctx.request_repaint();
}

/// Route typed [`crate::chat::SyncControlEventV2`] control events into [`crate::sync_state::SyncSessionRegistry`],
/// process `batchType == 2` (`MetadataEmbedded`) before `batchType == 1` (`Message`),
/// and wire `BackupReady.checksum` for V1 fallback.
pub(super) async fn handle_mobile_sync_controls(
    mut events: Vec<crate::chat::SyncControlEventV2>,
    s: Session,
    gui_tx: GuiTx,
    ctx: egui::Context,
    trigger_sync_on_login: bool,
) {
    use crate::chat::SyncControlEventV2;
    use crate::sync_state::SyncSessionRegistry;

    if events.is_empty() || !session_matches_active(&s) {
        return;
    }
    let uin = s
        .login
        .as_ref()
        .map(|l| l.uin.as_str())
        .unwrap_or_default()
        .to_string();

    events.sort_by_key(|ev| match ev {
        SyncControlEventV2::SyncV2Batch {
            batch_type: 2,
            idx,
            ..
        } => (0u8, idx.unwrap_or(0)),
        SyncControlEventV2::SyncV2Batch {
            batch_type: 1,
            idx,
            ..
        } => (2u8, idx.unwrap_or(u32::MAX)),
        SyncControlEventV2::SyncV2EmptyDone { .. } => (3u8, u32::MAX),
        _ => (1u8, 0u32),
    });

    for sync_ev in events {
        if !session_matches_active(&s) {
            return;
        }
        let _batch_inflight_pre = matches!(
            sync_ev,
            SyncControlEventV2::SyncV2Batch {
                batch_type: 1 | 2,
                ..
            }
        )
        .then(crate::history_sync::SyncV2InflightGuard::enter);
        let (duplicate_v2_error, had_prior_502) = match &sync_ev {
            SyncControlEventV2::SyncV2Error {
                sync_id,
                idx,
                is_last,
                ..
            } if !sync_id.is_empty() => SyncSessionRegistry::global()
                .with_session(sync_id, |st| {
                    let dup = st.step().is_terminal()
                        || idx.is_some_and(|batch_idx| {
                            st.responsed_batch_ids().contains(&batch_idx)
                                && (!*is_last || st.total_batches().is_some())
                        });
                    let prior_502 = st.last_error_code() == Some(502);
                    (dup, prior_502)
                })
                .unwrap_or((false, false)),
            _ => (false, false),
        };
        let _ = SyncSessionRegistry::global().apply_control_event(&sync_ev);

        match sync_ev {
            SyncControlEventV2::TransferAfterLogin { temp_key } => {
                crate::history_sync::set_latest_mobile_temp_key(&temp_key);
                if trigger_sync_on_login {
                    let known = crate::chat::load_threads_cache_for(&uin);
                    if let Some(wtx) = WORKER_TX.get() {
                        let _ = wtx.send(WorkerCmd::SyncPhoneMessages {
                            threads: known,
                            send_phone_prompt: false,
                        });
                    }
                }
            }
            SyncControlEventV2::WaitingConfirmOnPhone { sync_id } => {
                if !sync_id.is_empty()
                    && crate::history_sync::active_v2_sync_id().as_deref()
                        != Some(sync_id.as_str())
                {
                    crate::logger::log_sync(&format!(
                        "bỏ qua WaitingConfirmOnPhone session cũ: sync={sync_id}"
                    ));
                    continue;
                }
                let note = "📲 Đang chờ bạn bấm 'Đồng bộ' trên màn hình Zalo điện thoại…".to_string();
                if session_matches_active(&s) {
                    let _ = gui_tx.send(GuiEvent::StatusUpdate(note));
                    ctx.request_repaint();
                }
            }
            SyncControlEventV2::SyncV2MobileActive { sync_id } => {
                if !sync_id.is_empty()
                    && crate::history_sync::active_v2_sync_id().as_deref()
                        != Some(sync_id.as_str())
                {
                    continue;
                }
                crate::logger::log_sync(&format!("phone active (status=1): sync={sync_id}"));
                let note = "📱 Zalo trên điện thoại đã tiếp tục đồng bộ tin nhắn…".to_string();
                if session_matches_active(&s) {
                    let _ = gui_tx.send(GuiEvent::StatusUpdate(note));
                    ctx.request_repaint();
                }
            }
            SyncControlEventV2::MobileBusyRestoring { sync_id } => {
                if let Some(ref sid) = sync_id {
                    let active = crate::history_sync::active_v2_sync_id();
                    if active.is_none() || (!sid.is_empty() && active.as_deref() != Some(sid.as_str())) {
                        continue;
                    }
                }
                let note = if trigger_sync_on_login {
                    "⚠️ Điện thoại đang bận sao lưu/khôi phục phiên trước — hãy mở Zalo trên điện thoại xác nhận hoặc thử lại sau ít phút".to_string()
                } else {
                    "⏳ Điện thoại đang nén và chuẩn bị dữ liệu tin nhắn…".to_string()
                };
                if sync_id.is_none()
                    && crate::history_sync::PHONE_SYNC_V1_REQUESTED
                        .load(std::sync::atomic::Ordering::Acquire)
                {
                    crate::history_sync::set_last_mobile_sync_status(Some(note.clone()));
                }
                if session_matches_active(&s) {
                    let _ = gui_tx.send(GuiEvent::StatusUpdate(note));
                    ctx.request_repaint();
                }
            }
            SyncControlEventV2::UserConfirmed { sync_id, .. } => {
                if let Some(ref sid) = sync_id {
                    let active = crate::history_sync::active_v2_sync_id();
                    if active.is_none() || (!sid.is_empty() && active.as_deref() != Some(sid.as_str())) {
                        continue;
                    }
                }
                let note = "📲 Điện thoại đã xác nhận đồng bộ — đang nén và đóng gói tin nhắn…".to_string();
                if sync_id.is_none()
                    && crate::history_sync::PHONE_SYNC_V1_REQUESTED
                        .load(std::sync::atomic::Ordering::Acquire)
                {
                    crate::history_sync::set_last_mobile_sync_status(Some(note.clone()));
                }
                if session_matches_active(&s) {
                    let _ = gui_tx.send(GuiEvent::StatusUpdate(note));
                    ctx.request_repaint();
                }
            }
            SyncControlEventV2::UserRejected { sync_id } => {
                if let Some(ref sid) = sync_id {
                    let active = crate::history_sync::active_v2_sync_id();
                    if active.is_none() || (!sid.is_empty() && active.as_deref() != Some(sid.as_str())) {
                        continue;
                    }
                }
                let note = "⚠️ Bạn đã từ chối yêu cầu đồng bộ tin nhắn trên điện thoại".to_string();
                if sync_id.is_none()
                    && crate::history_sync::PHONE_SYNC_V1_REQUESTED
                        .load(std::sync::atomic::Ordering::Acquire)
                {
                    crate::history_sync::set_last_mobile_sync_status(Some(note.clone()));
                }
                if session_matches_active(&s) {
                    let _ = gui_tx.send(GuiEvent::StatusUpdate(note));
                    ctx.request_repaint();
                }
            }
            SyncControlEventV2::UserCancelled { sync_id } => {
                if let Some(ref sid) = sync_id {
                    let active = crate::history_sync::active_v2_sync_id();
                    if active.is_none() || (!sid.is_empty() && active.as_deref() != Some(sid.as_str())) {
                        continue;
                    }
                }
                let note = "Đã hủy đồng bộ tin nhắn trên điện thoại".to_string();
                if sync_id.is_none()
                    && crate::history_sync::PHONE_SYNC_V1_REQUESTED
                        .load(std::sync::atomic::Ordering::Acquire)
                {
                    crate::history_sync::set_last_mobile_sync_status(Some(note.clone()));
                }
                if session_matches_active(&s) {
                    let _ = gui_tx.send(GuiEvent::StatusUpdate(note));
                    ctx.request_repaint();
                }
            }
            SyncControlEventV2::MobileLowStorage { sync_id } => {
                if (!sync_id.is_empty()
                    && crate::history_sync::active_v2_sync_id().as_deref()
                        != Some(sync_id.as_str()))
                    || (sync_id.is_empty()
                        && !crate::history_sync::PHONE_SYNC_RUNNING
                            .load(std::sync::atomic::Ordering::Relaxed))
                {
                    continue;
                }
                crate::logger::log_sync(&format!("mobile low storage (status=9): sync={sync_id}"));
                let note = "⚠️ Điện thoại không đủ dung lượng trống để đóng gói tin nhắn".to_string();
                if session_matches_active(&s) {
                    let _ = gui_tx.send(GuiEvent::StatusUpdate(note));
                    ctx.request_repaint();
                }
            }
            SyncControlEventV2::MobileLogout { sync_id } => {
                if (!sync_id.is_empty()
                    && crate::history_sync::active_v2_sync_id().as_deref()
                        != Some(sync_id.as_str()))
                    || (sync_id.is_empty()
                        && !crate::history_sync::PHONE_SYNC_RUNNING
                            .load(std::sync::atomic::Ordering::Relaxed))
                {
                    continue;
                }
                crate::logger::log_sync(&format!("mobile logout (status=10): sync={sync_id}"));
                let note = "⚠️ Zalo trên điện thoại đã đăng xuất trong khi đồng bộ".to_string();
                if session_matches_active(&s) {
                    let _ = gui_tx.send(GuiEvent::StatusUpdate(note));
                    ctx.request_repaint();
                }
            }
            SyncControlEventV2::BackupReady {
                url,
                file_name,
                encrypted_key,
                checksum,
            } => {
                if !crate::history_sync::mark_backup_url_seen(&url) {
                    crate::logger::log_sync(&format!("bỏ qua BackupReady trùng: {file_name}"));
                    continue;
                }
                let status_dl = format!("📥 Đang tải và giải mã gói đồng bộ tin nhắn ({file_name})…");
                crate::history_sync::set_last_mobile_sync_status(Some(status_dl.clone()));
                if session_matches_active(&s) {
                    let _ = gui_tx.send(GuiEvent::StatusUpdate(status_dl));
                    ctx.request_repaint();
                }

                let v1_guard = crate::history_sync::SyncV2InflightGuard::enter();
                let checksum_opt = (!checksum.trim().is_empty()).then_some(checksum.as_str());
                match crate::history_sync::import_mobile_backup_container_with_checksum(
                    &s,
                    &url,
                    &encrypted_key,
                    checksum_opt,
                )
                .await
                {
                    Ok(count) => {
                        if v1_guard.is_current_run() {
                            let total = v1_guard.record_imported(count);
                            let note = format!("🎉 Đã giải mã & đồng bộ thành công {total} tin nhắn từ điện thoại vào ứng dụng!");
                            crate::history_sync::set_last_mobile_sync_status(Some(note.clone()));
                            if session_matches_active(&s) {
                                let epoch = crate::account_manager::account_epoch();
                                let _ = gui_tx.send(GuiEvent::StatusUpdate(note));
                                let updated = load_hydrated_threads_for_account(&uin, 50);
                                if session_matches_activation(&s, &uin, epoch) {
                                    let _ = gui_tx.send(GuiEvent::SyncThreadsUpdated {
                                        account: uin.clone(),
                                        epoch,
                                        threads: updated,
                                    });
                                }
                            }
                        }
                    }
                    Err(e) => {
                        if v1_guard.is_current_run() {
                            let err_note = format!("⚠️ Không thể giải mã gói đồng bộ ({file_name}): {e}");
                            crate::history_sync::set_last_mobile_sync_status(Some(err_note.clone()));
                            if session_matches_active(&s) {
                                let _ = gui_tx.send(GuiEvent::StatusUpdate(err_note));
                            }
                        }
                    }
                }
                ctx.request_repaint();
            }
            SyncControlEventV2::SyncV2Batch {
                url,
                sync_id,
                batch_type,
                idx: _,
                is_last,
            } => {
                if crate::history_sync::active_v2_sync_id().as_deref() != Some(sync_id.as_str()) {
                    if crate::history_sync::mark_stale_sync_v2_disposed(&sync_id) {
                        crate::logger::log_sync(&format!(
                            "bỏ qua + dọn 591 batch cũ: sync={} type={}",
                            sync_id, batch_type
                        ));
                        crate::socket::send_sync_ack_delete(
                            &sync_id,
                            crate::socket::SYNC_DISPOSE_OUTDATED,
                        );
                    }
                    continue;
                }

                if !crate::history_sync::mark_sync_v2_batch_seen(&sync_id, batch_type, &url) {
                    crate::logger::log_sync(&format!(
                        "bỏ qua batch trùng: sync={} type={}",
                        sync_id, batch_type
                    ));
                    continue;
                }

                let _ = SyncSessionRegistry::global()
                    .with_session_mut(&sync_id, |st| st.mark_batch_consumed(&url));

                if batch_type == 2 {
                    let inflight = crate::history_sync::SyncV2InflightGuard::enter();
                    let note = "📥 Đang giải mã thông tin phiên đồng bộ từ điện thoại…".to_string();
                    if session_matches_active(&s) {
                        let _ = gui_tx.send(GuiEvent::StatusUpdate(note));
                        ctx.request_repaint();
                    }
                    crate::logger::log_sync(&format!("batch meta về: sync={}", sync_id));
                    match crate::history_sync::import_sync_v2_meta_for_session(
                        &s,
                        Some(&sync_id),
                        &url,
                    )
                    .await
                    {
                        Ok((meta, embedded_imported)) => {
                            crate::history_sync::record_sync_v2_session(&sync_id, &meta.session_id);
                            if embedded_imported > 0 {
                                let total = inflight.record_imported(embedded_imported);
                                if session_matches_active(&s) {
                                    let epoch = crate::account_manager::account_epoch();
                                    let updated = load_hydrated_threads_for_account(&uin, 50);
                                    if session_matches_activation(&s, &uin, epoch) {
                                        let _ = gui_tx.send(GuiEvent::SyncThreadsUpdated {
                                            account: uin.clone(),
                                            epoch,
                                            threads: updated,
                                        });
                                        let _ = gui_tx.send(GuiEvent::StatusUpdate(format!(
                                            "📥 Đã giải mã {total} tin nhắn (+{embedded_imported} tin từ gói khóa phiên)…"
                                        )));
                                    }
                                }
                            } else if session_matches_active(&s) {
                                let _ = gui_tx.send(GuiEvent::StatusUpdate(
                                    "📲 Đã giải mã thông tin phiên từ điện thoại — đang chờ gói tin nhắn…".to_string(),
                                ));
                            }
                            if is_last {
                                crate::history_sync::mark_sync_v2_last_seen();
                            }
                            crate::logger::log_sync(&format!(
                                "meta OK: sync={} session={} embedded_msgs={}",
                                sync_id, meta.session_id, embedded_imported
                            ));
                            drop(inflight);
                        }
                        Err(e) => {
                            drop(inflight);
                            let _ = SyncSessionRegistry::global().with_session_mut(&sync_id, |st| {
                                st.fail_session_record(crate::sync_state::SyncFailureReason::CryptoError);
                            });
                            let err = format!("⚠️ Lỗi giải mã phiên Sync v2 ({sync_id}): {e}");
                            crate::logger::log_sync(&format!("meta FAIL: sync={} err={}", sync_id, e));
                            if session_matches_active(&s) {
                                let _ = gui_tx.send(GuiEvent::StatusUpdate(err));
                            }
                        }
                    }
                    ctx.request_repaint();
                } else if batch_type == 1 {
                    let inflight = crate::history_sync::SyncV2InflightGuard::enter();
                    let s_batch = s.clone();
                    let uin_batch = uin.clone();
                    let gui_tx_batch = gui_tx.clone();
                    let ctx_batch = ctx.clone();
                    tokio::spawn(async move {
                        process_sync_v2_msg_batch(
                            &s_batch,
                            &uin_batch,
                            &sync_id,
                            &url,
                            is_last,
                            &gui_tx_batch,
                            &ctx_batch,
                            Some(inflight),
                        )
                        .await;
                    });
                } else {
                    crate::logger::log_sync(&format!(
                        "batch unknown type: sync={} type={} last={}",
                        sync_id, batch_type, is_last
                    ));
                }
            }
            SyncControlEventV2::SyncV2EmptyDone { sync_id, .. } => {
                if !sync_id.is_empty()
                    && crate::history_sync::active_v2_sync_id().as_deref() != Some(sync_id.as_str())
                {
                    continue;
                }
                crate::logger::log_sync(&format!(
                    "sync v2 empty done (isLast=1, no url): sync={sync_id}"
                ));
                crate::history_sync::mark_sync_v2_last_seen();
                let fin = "🎉 Đã đồng bộ thành công (không có tin nhắn mới cần tải thêm từ điện thoại)!".to_string();
                if session_matches_active(&s) {
                    let _ = gui_tx.send(GuiEvent::StatusUpdate(fin));
                    ctx.request_repaint();
                }
            }
            SyncControlEventV2::SyncV2MobileIdle { sync_id } => {
                if !sync_id.is_empty()
                    && crate::history_sync::active_v2_sync_id().as_deref() != Some(sync_id.as_str())
                {
                    continue;
                }
                if !sync_id.is_empty() {
                    let sid_wake = sync_id.clone();
                    let _ = SyncSessionRegistry::global()
                        .with_session_mut(&sid_wake, |st| st.mark_wakeup_sent());
                    tokio::spawn(async move {
                        let res = crate::socket::send_mobile_wakeup_and_wait(&sid_wake).await;
                        crate::logger::log_sync(&format!(
                            "phone idle (status=2): sync={sid_wake} wakeup_592_ok={}",
                            res.is_ok()
                        ));
                    });
                }
                let note = "📱 Zalo trên điện thoại đang tạm nghỉ (nền) — hãy giữ màn hình Zalo trên điện thoại mở để tiếp tục gửi tin nhắn…".to_string();
                if session_matches_active(&s) {
                    let _ = gui_tx.send(GuiEvent::StatusUpdate(note));
                    ctx.request_repaint();
                }
            }
            SyncControlEventV2::SyncV1Status {
                pc_name,
                public_key,
                status,
            } => {
                use crate::chat::MobileSyncV1Status;

                if !crate::history_sync::PHONE_SYNC_V1_REQUESTED
                    .load(std::sync::atomic::Ordering::Acquire)
                    || pc_name != s.computer_name
                    || crate::history_sync::get_sync_public_key().as_deref()
                        != Some(public_key.as_str())
                {
                    continue;
                }
                crate::logger::log_sync(&format!("V1 phone status: {status:?}"));
                if let MobileSyncV1Status::Failed(code) = status {
                    let note = format!("⚠️ Lỗi đồng bộ V1 từ điện thoại (mã {code})");
                    crate::history_sync::set_last_mobile_sync_status(Some(note.clone()));
                    if session_matches_active(&s) {
                        let _ = gui_tx.send(GuiEvent::StatusUpdate(note));
                        ctx.request_repaint();
                    }
                }
            }
            SyncControlEventV2::SyncV2Error {
                sync_id,
                idx,
                err,
                message,
                is_last,
            } => {
                if !sync_id.is_empty()
                    && crate::history_sync::active_v2_sync_id().as_deref() != Some(sync_id.as_str())
                {
                    if is_last || idx.is_none() || matches!(idx, Some(0 | 1)) {
                        crate::logger::log_sync(&format!(
                            "bỏ qua SyncV2Error session cũ: sync={sync_id} idx={idx:?} err={err} last={is_last}"
                        ));
                    }
                    continue;
                }
                if sync_id.is_empty()
                    && !crate::history_sync::PHONE_SYNC_RUNNING
                        .load(std::sync::atomic::Ordering::Relaxed)
                {
                    continue;
                }
                if duplicate_v2_error {
                    continue;
                }
                if err != 502 || !had_prior_502 || is_last {
                    crate::logger::log_sync(&format!(
                        "sync v2 error: sync={sync_id} idx={idx:?} err={err} last={is_last} msg={message}"
                    ));
                }
                let sync_running = crate::history_sync::PHONE_SYNC_RUNNING
                    .load(std::sync::atomic::Ordering::Relaxed);
                let total = crate::history_sync::sync_v2_imported_count();
                if let Some(note) = crate::history_sync::v2_error_status_note(
                    err,
                    is_last,
                    total,
                    sync_running,
                    had_prior_502,
                    &message,
                )
                .filter(|_| session_matches_active(&s))
                {
                    let _ = gui_tx.send(GuiEvent::StatusUpdate(note));
                    ctx.request_repaint();
                }
            }
        }
    }
}

/// One-shot drain acknowledgement shared between the GUI exit path and the
/// FIFO draft-writer thread ([`WorkerCmd::FlushDrafts`]).
#[derive(Debug)]
pub struct DraftFlushAck {
    done: std::sync::Mutex<bool>,
    drained: std::sync::Condvar,
}

impl DraftFlushAck {
    /// Create a fresh, unsignalled acknowledgement.
    pub fn new() -> Self {
        Self {
            done: std::sync::Mutex::new(false),
            drained: std::sync::Condvar::new(),
        }
    }

    /// Signal that the writer has drained everything queued before the flush.
    pub fn signal(&self) {
        let mut done = self.done.lock().unwrap_or_else(|p| p.into_inner());
        *done = true;
        self.drained.notify_all();
    }

    /// Wait up to `timeout` for the drain signal; `true` when it arrived.
    pub fn wait_timeout(&self, timeout: std::time::Duration) -> bool {
        let done = self.done.lock().unwrap_or_else(|p| p.into_inner());
        if *done {
            return true;
        }
        let (guard, _outcome) = self
            .drained
            .wait_timeout(done, timeout)
            .unwrap_or_else(|p| p.into_inner());
        *guard
    }
}

impl Default for DraftFlushAck {
    fn default() -> Self {
        Self::new()
    }
}

/// One item on the FIFO star-writer channel.
struct StarWrite {
    uin: String,
    epoch: u64,
    thread_id: String,
    msg_id: String,
    starred: bool,
}

/// One item on the FIFO draft-writer channel.
enum DraftWrite {
    /// Persist (or delete, when blank) one draft row.
    Draft {
        uin: String,
        thread_id: String,
        text: String,
        reply_ref: String,
    },
    /// Everything queued ahead of this marker has been written; signal `ack`.
    Flush(std::sync::Arc<DraftFlushAck>),
}

pub enum WorkerCmd {
    /// Select a Desktop backup without blocking the GUI.
    PickDesktopBackup {
        operation: std::sync::Arc<BackupOperation>,
    },
    /// Recover a verified key from the locally signed-in Zalo app.
    RecoverDesktopBackupKey {
        path: std::path::PathBuf,
        operation: std::sync::Arc<BackupOperation>,
    },
    /// Import a Desktop backup for the active account.
    ImportDesktopBackup {
        path: std::path::PathBuf,
        key: zeroize::Zeroizing<String>,
        operation: std::sync::Arc<BackupOperation>,
    },
    /// Pick the destination path for an own-format backup export.
    PickOwnBackupDest {
        operation: std::sync::Arc<BackupOperation>,
    },
    /// Export the active account store to an own password-protected
    /// `.ctdozlite-backup` at `dest`. The password is memory-only.
    ///
    /// `GuiEvent` lives in `src/gui.rs`, outside this slice's files, and has no
    /// export terminal variant yet, so completion reuses `BackupFileSelected`
    /// (clears the operation) plus `ScriptToast` (shows the result text). The
    /// integrator should add
    /// `BackupExportFinished { operation, result: Result<OwnBackupExportReport, String> }`
    /// plus its handler and replace that pair.
    ExportOwnBackup {
        dest: std::path::PathBuf,
        password: zeroize::Zeroizing<String>,
        operation: std::sync::Arc<BackupOperation>,
    },
    /// Pick an existing own-format backup file to restore.
    PickOwnBackupSource {
        operation: std::sync::Arc<BackupOperation>,
    },
    /// Restore an own password-protected `.ctdozlite-backup` at `path` into
    /// the active account store. The password is memory-only and is never
    /// logged; classified in-process only, exactly like
    /// [`WorkerCmd::ExportOwnBackup`].
    ImportOwnBackup {
        path: std::path::PathBuf,
        password: zeroize::Zeroizing<String>,
        operation: std::sync::Arc<BackupOperation>,
    },
    /// Read OS authorization without prompting.
    ReadNotificationAuthorization {
        request_id: u64,
    },
    /// Request OS authorization following an explicit Settings click.
    RequestNotificationAuthorization {
        request_id: u64,
    },
    RequestQr,
    LoginPassword {
        phone: String,
        pass: String,
    },
    RefreshThreads,
    RefreshThreadsManual,
    PollMessages {
        account_uin: String,
        epoch: u64,
        known_threads: Vec<(String, String, bool)>,
    },
    LoadLocalHistory(LocalHistoryRequest),
    /// Read one page of stored media messages for the drawer off the UI
    /// thread; answered by `GuiEvent::MediaPageLoaded`.
    LoadMediaPage {
        request_id: u64,
        thread_id: String,
        has: crate::store::SearchHas,
        before: Option<(i64, String)>,
        limit: usize,
    },
    /// Search one thread's stored messages off the UI thread.
    ///
    /// The result is delivered as [`GuiEvent::ThreadSearchResults`] and then
    /// parked in [`ThreadSearchResult`] for the workspace poll, so
    /// `request_id` (a UI-issued token) lets the UI drop stale completions.
    SearchThreadMessages {
        thread_id: String,
        query: String,
        request_id: u64,
    },
    LoadGroupHistory {
        group_id: String,
        is_group: bool,
        /// Messages the GUI already holds. SQLite is read `have + 300` deep, so each
        /// "Tải thêm" reaches further back instead of re-reading the same newest 500.
        have: usize,
        /// `true` when triggered by an explicit user click ("Tải thêm" / "Đồng bộ"),
        /// `false` for background auto-hydration on thread open.
        user_initiated: bool,
    },
    /// Page group / Cloud history back from the server into SQLite: (id, name, is_group).
    SyncHistory {
        threads: Vec<(String, String, bool)>,
    },
    SendMessage {
        to_id: String,
        text: String,
        is_group: bool,
        /// Optimistic bubble's client id, carried verbatim to the wire
        /// `cliMsgId` when non-empty; empty keeps the reservation-or-mint
        /// fallback. This is the only channel that crosses IPC, so remote
        /// sends and retries must fill it.
        client_message_id: String,
    },
    SendQuote {
        to_id: String,
        text: String,
        quoted: ChatMessage,
        is_group: bool,
        /// Same carried-id contract as [`WorkerCmd::SendMessage`].
        client_message_id: String,
    },
    Forward {
        target_id: String,
        target_is_group: bool,
        msg: ChatMessage,
        target_name: String,
    },
    /// Forward several messages to one target, one request per message in selection order.
    ForwardMany {
        target_id: String,
        target_is_group: bool,
        msgs: Vec<ChatMessage>,
        target_name: String,
    },
    React {
        to_id: String,
        is_group: bool,
        msg: ChatMessage,
        reaction: String,
    },
    DeleteForMe {
        to_id: String,
        is_group: bool,
        msg: ChatMessage,
    },
    RecallMessage {
        to_id: String,
        is_group: bool,
        msg: ChatMessage,
    },
    /// Sửa tin (WaveA3): recall tin cũ rồi gửi tin mới; worker báo
    /// `GuiEvent::MessageEdited` để GUI gắn cờ + lưu bản cũ.
    EditMessageCommit {
        to_id: String,
        is_group: bool,
        old_msg: ChatMessage,
        new_text: String,
    },
    SendSticker {
        to_id: String,
        sticker_id: u64,
        cate_id: u64,
        sticker_type: u32,
        is_group: bool,
    },
    /// Send a native contact card (`msgType` 6 forward core) to one conversation.
    SendContactCard {
        to_id: String,
        contact_uid: String,
        contact_name: String,
        is_group: bool,
    },
    /// Send one tray GIF (`src=1` panel picks). `client_message_id` carries
    /// the optimistic bubble's id verbatim when non-empty (also across IPC);
    /// empty keeps the worker's reservation-or-mint fallback.
    SendGif {
        to_id: String,
        gif: crate::chat::GifItem,
        is_group: bool,
        client_message_id: String,
    },
    /// Search GIFs by keyword through the sticker host's Giphy proxy.
    SearchGifs {
        keyword: String,
        offset: u32,
    },
    /// Fetch one trending GIF page through the sticker host's Giphy proxy.
    FetchGifTrending {
        offset: u32,
    },
    /// Open a native picker and queue the chosen files in the composer.
    PickAttachments {
        mode: super::attachments::PickMode,
    },
    /// Decode previews for already-known paths (clipboard file list, drag-and-drop).
    PrepareAttachments {
        paths: Vec<std::path::PathBuf>,
    },
    /// Upload and send queued items one after another. Album photos are moved together to
    /// the first photo's position (see `attachments::album_send_order_for`) so they form one
    /// album; everything else keeps its order. `caption` goes on the first photo or video,
    /// or, when the queue has neither, is sent as a text message after the files.
    SendAttachments {
        to_id: String,
        is_group: bool,
        items: Vec<crate::chat::SendAttachmentItem>,
        caption: String,
        original_hd: bool,
    },
    /// Stop the running attachment upload queue at the next chunk/file boundary.
    CancelUploads,
    TriggerScreenshot,
    SendVoice {
        to_id: String,
        is_group: bool,
        voice_path: std::path::PathBuf,
        voice_dir: Option<std::path::PathBuf>,
        mime: String,
        duration_secs: u64,
    },
    SendTyping {
        thread_id: String,
        is_group: bool,
    },
    FetchStickerImage {
        key: String,
        url: String,
    },
    /// Decode a restored image for the originating account's cache generation.
    FetchBackupImage {
        scope: std::sync::Arc<BackupMediaScope>,
        key: String,
        media_id: String,
    },
    FetchZInstantCard {
        msg_id: String,
        url: String,
        base_card: crate::chat::OaRichCard,
    },
    /// Fetch and stitch a cookieless OpenStreetMap raster preview centered on `(lat, lon)`.
    FetchMapPreview {
        key: String,
        lat: f64,
        lon: f64,
        zoom: u8,
        width: u32,
        height: u32,
    },
    FetchStickerStore,
    FetchStickerPack {
        cate_id: u64,
        name: String,
    },
    SearchStickers {
        keyword: String,
    },
    SuggestComposerStickers {
        keyword: String,
    },
    /// Sidebar message search over stored history. `generation` is echoed in
    /// `GuiEvent::MessageSearchResults` so the GUI drops stale answers.
    SearchMessages {
        query: String,
        generation: u64,
    },
    ParseLinkPreview {
        url: String,
    },
    TranslateMessage {
        thread_id: String,
        msg_id: String,
        text: String,
        target_lang: String,
        /// Nguồn do user chọn ("auto" = heuristic), đi kèm để worker báo đúng.
        source_lang: String,
        /// Generation do GUI cấp, tăng mỗi lần bấm Dịch trên cùng tin.
        generation: u64,
    },
    LookupPhone {
        phone: String,
    },
    StartCall {
        partner_id: String,
        partner_name: String,
        partner_avatar: Option<String>,
        is_video: bool,
        is_group: bool,
    },
    AnswerCall {
        accept: bool,
        cam_start_off: bool,
        /// Call id of the overlay that initiated the answer ("" = unverified).
        call_id: String,
    },
    SetCallMediaState {
        is_on_mic: bool,
        is_on_cam: bool,
    },
    HoldCall {
        hold: bool,
    },
    /// Start or stop local screen-share signalling in the active call.
    SetCallScreenShare {
        sharing: bool,
        is_on_mic: bool,
    },
    /// Switch mic/camera/speaker devices and mic gain during a call (`""` = system default).
    SetCallDevices {
        mic: String,
        camera: String,
        speaker: String,
        gain: u32,
        /// Noise suppression toggle from the GUI (default off).
        ns_enabled: bool,
        /// Call adaptation ladder toggle from the GUI (default off).
        adapt_enabled: bool,
        /// Acoustic echo cancellation toggle from the GUI (default on).
        aec_enabled: bool,
        /// Automatic gain control toggle from the GUI (default on).
        agc_enabled: bool,
    },
    InviteGroupCallMembers {
        user_ids: Vec<String>,
    },
    EndCall,
    AddFriend {
        user_id: String,
        user_name: String,
    },
    CheckFriendStatus {
        user_id: String,
    },
    AcceptFriend {
        user_id: String,
        user_name: String,
    },
    RejectFriend {
        user_id: String,
        user_name: String,
    },
    UndoFriend {
        user_id: String,
        user_name: String,
    },
    PersistThreads {
        uin: String,
        epoch: u64,
        threads: Vec<Thread>,
    },
    /// Persist one composer draft row (text + reply reference) off the UI
    /// thread. A FIFO writer keeps writes ordered so an older draft can never
    /// overwrite a newer one; the row is deleted when both fields are blank.
    /// `uin` is the account the draft belongs to (captured when it was typed),
    /// so a later account switch neither loses nor misplaces it.
    SaveDraft {
        uin: String,
        thread_id: String,
        text: String,
        reply_ref: String,
    },
    /// Read one thread's persisted draft off the UI thread and answer with
    /// [`GuiEvent::DraftRestored`] (empty text when there is none or the read
    /// fails, so the GUI's restore-inflight marker always clears).
    LoadDraft {
        uin: String,
        thread_id: String,
    },
    /// Persist one message's starred state to its account store off the UI
    /// thread; answered by [`GuiEvent::MessageStarred`] so the GUI can roll
    /// its optimistic flag back on failure. `uin`/`epoch` name the account
    /// the toggle was made under, echoed back for stale-result rejection.
    SetMessageStarred {
        uin: String,
        epoch: u64,
        thread_id: String,
        msg_id: String,
        starred: bool,
    },
    /// Ask the FIFO draft writer to drain every write queued before this
    /// command, then signal `ack`. Bounded-wait exit flush only; in remote
    /// mode this variant is never forwarded (the daemon owns the writer).
    FlushDrafts {
        ack: std::sync::Arc<DraftFlushAck>,
    },
    CheckForUpdates {
        silent: bool,
    },
    DownloadAndApplyUpdate {
        download_url: String,
        asset_name: String,
        target_version: String,
        expected_sha256: Option<String>,
    },
    Logout,
    /// Clear active credentials, `app_lock.json`, and all multi-account session snapshots,
    /// then sign out without preserving credentials (`Forgot passcode` flow).
    ForgetLockAndSignOutAll,
    /// Delete local message data (`zalo_history.db` + `threads_cache.json`) without
    /// touching credentials. Separate from [`WorkerCmd::Logout`] by design (#21).
    WipeLocalData,
    PinThread {
        thread_id: String,
        is_group: bool,
        pin: bool,
        /// GUI-assigned sequence of this optimistic toggle.
        op_seq: u64,
    },
    /// Reload pinned board items for one conversation (server is the source of truth).
    RefreshBoardPins {
        thread_id: String,
        is_group: bool,
    },
    /// Fetch one group poll (`/api/poll/detail`); answered by `GuiEvent::PollDetailLoaded`.
    FetchPoll {
        poll_id: String,
    },
    /// Submit the full new selection for a poll, then re-read it. Answered by
    /// `GuiEvent::PollVoted`, followed by `GuiEvent::PollDetailLoaded` when the vote succeeded.
    VotePoll {
        poll_id: String,
        option_ids: Vec<i64>,
    },
    /// Create a poll in a group thread; answered by `GuiEvent::PollCreated`.
    CreatePoll {
        thread_id: String,
        draft: crate::poll::PollCreateDraft,
    },
    /// Share a poll to the group board; answered by `GuiEvent::PollShared`.
    SharePoll {
        poll_id: String,
    },
    /// Close a poll the user created; answered by `GuiEvent::PollLocked`, followed by
    /// `GuiEvent::PollDetailLoaded` when the close succeeded.
    LockPoll {
        poll_id: String,
    },
    /// Add one option to a poll; answered by `GuiEvent::PollOptionAdded`, followed by
    /// `GuiEvent::PollDetailLoaded` when the add succeeded.
    AddPollOption {
        poll_id: String,
        content: String,
        voted_option_ids: Vec<i64>,
    },
    /// Pin/unpin a single chat message through the group-board API (#119 follow-up).
    PinMessage {
        thread_id: String,
        is_group: bool,
        msg: crate::chat::ChatMessage,
        pin: bool,
        /// Board topic id, required to unpin a previously pinned message.
        topic_id: String,
    },
    MarkThreadUnread {
        thread_id: String,
        is_group: bool,
        unread: bool,
        /// GUI-assigned sequence of this optimistic toggle.
        op_seq: u64,
    },
    MuteThread {
        thread_id: String,
        is_group: bool,
        duration_sec: i64,
        mute: bool,
    },
    HideThread {
        thread_id: String,
        is_group: bool,
        hide: bool,
        /// GUI-assigned sequence of this optimistic toggle.
        op_seq: u64,
    },
    /// Toggle `archivedChatStatus` (`split_priority_inbox`) via `/api/setting/update`.
    SetSplitPriorityInbox {
        uin: String,
        activation_gen: u64,
        enabled: bool,
        previous: bool,
        op_seq: u64,
    },
    /// Move a conversation between "Ưu tiên" and "Khác" via `/api/archivedchat/update`.
    UpdateArchivedThread {
        uin: String,
        activation_gen: u64,
        thread_id: String,
        is_group: bool,
        archive: bool,
        previous_archived: bool,
        version: i64,
        op_seq: u64,
    },
    /// Bật/tắt tin nhắn tự xoá local-only (`duration_sec <= 0` = tắt).
    SetThreadVanish {
        thread_id: String,
        duration_sec: i64,
    },
    DeleteThread {
        thread_id: String,
        is_group: bool,
        last_cli_msg_id: String,
    },
    /// Rời nhóm Zalo (endpoint `/api/group/leave`, cmd 11189)
    LeaveGroup {
        uin: String,
        activation_gen: u64,
        group_id: String,
        silent: bool,
    },
    FetchSocialProfile {
        target_uid: String,
    },
    FetchGroupMembers {
        group_id: String,
    },
    FetchMySocialAvatars {
        page: u32,
        count: u32,
    },
    FetchTimelineFeed {
        friend_uids: Vec<String>,
        shared_media_by_uid: std::collections::HashMap<String, Vec<crate::feed::FeedMedia>>,
    },
    SyncPhoneMessages {
        threads: Vec<Thread>,
        send_phone_prompt: bool,
    },
    /// Confirm or decline a sync message session (`POST /api/syncmsg/confirm`, cmd `12111`).
    ConfirmSyncMsg {
        sync_id: String,
        confirmed: bool,
    },
    /// Cancel any active phone sync attempt and resend a fresh Sync V2/V1 request (`RESEND_REQUEST_SYNC`).
    ResendPhoneSyncRequest {
        threads: Vec<Thread>,
    },
    SetProxy {
        proxy_url: String,
    },
    DownloadFile {
        url: String,
        file_name: String,
        download_dir: String,
        backup_scope: std::sync::Arc<BackupMediaScope>,
    },
    /// Save a photo or video into the configured user download directory
    /// (falling back to [`crate::account_manager::os_downloads_dir`]);
    /// answered with `GuiEvent::MediaSaved`.
    SaveMedia {
        url: String,
        /// Display name or title; used as the file name when it looks like one.
        file_name: String,
        download_dir: String,
        cached_path: Option<std::path::PathBuf>,
        backup_scope: std::sync::Arc<BackupMediaScope>,
    },
    /// Cancel the download-manager transfer behind row `id`; every coalesced row ends cancelled.
    CancelDownload {
        id: u64,
    },
    /// Fetch full-resolution image bytes, decode preview, and enumerate OS printers.
    LoadPrintPreview {
        request_id: u64,
        url: String,
        fallback_url: Option<String>,
        backup_scope: std::sync::Arc<BackupMediaScope>,
    },
    /// Fetch and decode the full-resolution source pixels for the photo editor.
    LoadPhotoEditorSource {
        request_id: u64,
        url: String,
        fallback_url: Option<String>,
        backup_scope: std::sync::Arc<BackupMediaScope>,
    },
    /// Send decoded image payload to the OS printer off the UI thread.
    ExecuteImagePrint {
        request_id: u64,
        image_bytes: std::sync::Arc<Vec<u8>>,
        doc_name: String,
        options: crate::image_print::PrintOptions,
    },
    /// Compose the configured print page to a PNG file inside the user download directory.
    ExportPrintPagePng {
        request_id: u64,
        image_bytes: std::sync::Arc<Vec<u8>>,
        doc_name: String,
        options: crate::image_print::PrintOptions,
        download_dir: String,
    },
    /// Tải bytes tài liệu (giới hạn 10MB) + trích text xem trước trong app.
    FetchDocPreview {
        msg_id: String,
        url: String,
        file_name: String,
    },
    /// Read an image from the clipboard on the worker; answered with `GuiEvent::ClipboardImageReady`.
    ReadClipboardImage,
    /// Copy a photo itself to the OS clipboard on the worker; answered with `GuiEvent::ImageCopiedToClipboard`.
    /// `backup-media:` urls answer `Unavailable` (documented limitation: no resumable byte source here).
    CopyImageToClipboard { request_id: u64, url: String },
    FetchVideoThumbnail {
        key: String,
        url: String,
    },
    /// Page one drawer media list of a thread from SQLite. The answer comes
    /// back as [`GuiEvent::ThreadMediaPageLoaded`] so the UI thread never
    /// waits on the database.
    LoadThreadMediaPage {
        thread_id: String,
        category: crate::store::ThreadMediaCategory,
        cursor: Option<String>,
        limit: usize,
        request_seq: u64,
    },
    SendSeen {
        thread_id: String,
        is_group: bool,
        last_msg_id: String,
    },
    SwitchAccount {
        target_uin: String,
    },
}

static BACKUP_RUNNING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub(super) static WORKER_TX: std::sync::OnceLock<tokio::sync::mpsc::UnboundedSender<WorkerCmd>> =
    std::sync::OnceLock::new();

static QR_LOGIN_ACTIVE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Cached idle auto-lock timeout in seconds (`0` suppresses non-wake watchdog repaints).
static IDLE_LOCK_TIMEOUT_SECS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Update the worker watchdog's cached idle auto-lock timeout (`0` disables idle ticks).
pub(super) fn set_idle_lock_timeout_secs(secs: u64) {
    IDLE_LOCK_TIMEOUT_SECS.store(secs, std::sync::atomic::Ordering::Relaxed);
}

/// Monotonic generation counter bumped whenever poll cursors are reset or a new login starts.
static POLL_RESET_EPOCH: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Increment and return the current poll-cursor reset generation.
fn bump_poll_reset_epoch() -> u64 {
    POLL_RESET_EPOCH
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        .wrapping_add(1)
}

/// Return the current poll-cursor reset generation.
fn current_poll_reset_epoch() -> u64 {
    POLL_RESET_EPOCH.load(std::sync::atomic::Ordering::SeqCst)
}

static QR_COOLDOWN_UNTIL: std::sync::OnceLock<std::sync::Mutex<Option<std::time::Instant>>> =
    std::sync::OnceLock::new();

fn qr_cooldown_remaining_secs() -> Option<u64> {
    let lock = QR_COOLDOWN_UNTIL.get_or_init(|| std::sync::Mutex::new(None));
    let mut guard = lock.lock().ok()?;
    let until = (*guard)?;
    let now = std::time::Instant::now();
    if until > now {
        Some((until - now).as_secs().max(1))
    } else {
        *guard = None;
        None
    }
}

fn set_qr_cooldown(secs: u64) {
    let lock = QR_COOLDOWN_UNTIL.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(mut guard) = lock.lock() {
        *guard = Some(std::time::Instant::now() + std::time::Duration::from_secs(secs.max(1)));
    }
}

fn build_qr_color_image(q: &crate::qr::QrLogin) -> Option<egui::ColorImage> {
    if let Some(payload) = q.payload() {
        if let Ok(code) = qrcode::QrCode::new(payload.as_bytes()) {
            let w = code.width();
            let quiet_zone = 4;
            let total_w = w + quiet_zone * 2;
            let mut pixels = Vec::with_capacity(total_w * total_w * 4);
            for y in 0..total_w {
                for x in 0..total_w {
                    let in_qr = x >= quiet_zone
                        && x < quiet_zone + w
                        && y >= quiet_zone
                        && y < quiet_zone + w;
                    let dark = in_qr
                        && (code[(x - quiet_zone, y - quiet_zone)] == qrcode::Color::Dark);
                    let c = if dark {
                        [15, 23, 42, 255]
                    } else {
                        [255, 255, 255, 255]
                    };
                    pixels.extend_from_slice(&c);
                }
            }
            return Some(egui::ColorImage::from_rgba_unmultiplied(
                [total_w, total_w],
                &pixels,
            ));
        }
    }
    if let Some(b64_raw) = q.base64_png.as_deref() {
        use base64::{engine::general_purpose::STANDARD as B64, Engine};
        let b64 = b64_raw
            .trim()
            .strip_prefix("data:image/png;base64,")
            .unwrap_or(b64_raw.trim());
        if let Ok(bytes) = B64.decode(b64) {
            if let Ok(dyn_img) = image::load_from_memory(&bytes) {
                let rgba = dyn_img.to_rgba8();
                let size = [rgba.width() as usize, rgba.height() as usize];
                return Some(egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()));
            }
        }
    }
    None
}

/// First non-zero `error_code` in a response envelope or its wrapped payload
/// (`data` object, JSON string, or `data.data`), mirroring the unread checks.
pub(super) fn resp_error_code(resp: &serde_json::Value) -> Option<i64> {
    fn code_of(value: &serde_json::Value) -> Option<i64> {
        value
            .get("error_code")
            .and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
            })
            .filter(|c| *c != 0)
    }
    if let Some(code) = code_of(resp) {
        return Some(code);
    }
    let data = resp.get("data")?;
    if let Some(code) = code_of(data) {
        return Some(code);
    }
    if let Some(text) = data.as_str() {
        let parsed: serde_json::Value = serde_json::from_str(text).ok()?;
        if let Some(code) = code_of(&parsed) {
            return Some(code);
        }
        return parsed.get("data").and_then(code_of);
    }
    data.get("data").and_then(code_of)
}

/// Mirror one successfully forwarded message into the target thread's UI state.
///
/// Shared by the single-Forward and ForwardMany worker paths so both emit the
/// same events for sticker, rich-link and plain-text forwards.
fn emit_forward_sent_events(
    gui_tx: &GuiTx,
    target_id: &str,
    msg: &ChatMessage,
    client_id: u64,
    resp: &serde_json::Value,
) {
    let msg_id = extract_msg_id(resp);
    if let Some(sid) = msg.sticker_id.filter(|v| *v > 0) {
        let _ = gui_tx.send(GuiEvent::StickerSent {
            client_message_id: client_id.to_string(),
            thread_id: target_id.to_string(),
            msg_id,
            sticker_id: sid,
            cate_id: msg.sticker_cate_id.unwrap_or(0),
            sticker_type: msg.sticker_type.unwrap_or(7),
        });
    } else if msg.kind == crate::message_model::MessageKind::Contact
        && msg
            .contact_uid
            .as_deref()
            .is_some_and(|u| !u.trim().is_empty())
    {
        let _ = gui_tx.send(GuiEvent::ContactCardSent {
            client_message_id: client_id.to_string(),
            thread_id: target_id.to_string(),
            msg_id,
            contact_uid: msg
                .contact_uid
                .as_deref()
                .unwrap_or_default()
                .trim()
                .to_string(),
        });
    } else if msg.kind == crate::message_model::MessageKind::Gif {
        let [width, height] = msg.media_size.unwrap_or([0, 0]);
        let gif = crate::chat::GifItem {
            thumb: msg
                .link_thumb
                .clone()
                .unwrap_or_else(|| msg.link_url.clone().unwrap_or_default()),
            href: msg.link_url.clone().unwrap_or_default(),
            width,
            height,
            ..Default::default()
        };
        let _ = gui_tx.send(GuiEvent::GifSent {
            client_message_id: client_id.to_string(),
            thread_id: target_id.to_string(),
            msg_id,
            gif_id: gif.id.clone(),
            gif,
        });
    } else if msg.link_url.is_some() {
        let clean_text = if let Some(stripped) = msg.text.strip_prefix("[Đã thu hồi] ") {
            stripped
        } else {
            &msg.text
        };
        let out_msg = ChatMessage {
            id: if msg_id.is_empty() {
                format!("out_{client_id}")
            } else {
                msg_id
            },
            client_message_id: client_id.to_string(),
            sender: "Tôi".into(),
            text: clean_text.to_string(),
            time: crate::ui::clock(),
            is_outgoing: true,
            ts: crate::login::unix_now() * 1000,
            delivery: crate::message_model::DeliveryState::ServerAccepted,
            link_url: msg.link_url.clone(),
            link_thumb: msg.link_thumb.clone(),
            link_src: msg.link_src.clone(),
            ..Default::default()
        };
        let _ = gui_tx.send(GuiEvent::AttachmentSent {
            thread_id: target_id.to_string(),
            msg: out_msg,
        });
    } else {
        let clean_text = if let Some(stripped) = msg.text.strip_prefix("[Đã thu hồi] ") {
            stripped
        } else {
            &msg.text
        };
        let _ = gui_tx.send(GuiEvent::MessageSent {
            client_message_id: client_id.to_string(),
            thread_id: target_id.to_string(),
            text: clean_text.to_string(),
            msg_id,
        });
    }
}

static MUTE_SYNC_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn bump_mute_sync_epoch() -> u64 {
    MUTE_SYNC_EPOCH.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1
}

/// Fetch `/api/social/profile/getmute`, merge into `threads`, and emit `MuteSnapshotSynced`
/// only when `getmute` succeeds (`error_code == 0`) for the currently active account.
pub(super) async fn sync_mute_snapshot_for_session(
    s: &Session,
    threads: &mut [crate::chat::Thread],
    gui_tx: &GuiTx,
) {
    let activation_gen = crate::account_manager::account_epoch();
    let uin = s
        .login
        .as_ref()
        .map(|l| l.uin.clone())
        .unwrap_or_default();
    let mute_epoch = MUTE_SYNC_EPOCH.load(std::sync::atomic::Ordering::SeqCst);
    match crate::chat::get_mute_conversations(s).await {
        Ok(mute_resp) => {
            if let Some(code) = resp_error_code(&mute_resp) {
                crate::logger::log_error("gui::mute_sync", &format!("getmute error_code={code}"));
                return;
            }
            if MUTE_SYNC_EPOCH.load(std::sync::atomic::Ordering::SeqCst) != mute_epoch {
                return;
            }
            crate::unread::merge_mute_metadata(threads, &mute_resp);
            if session_matches_activation(s, &uin, activation_gen)
                && MUTE_SYNC_EPOCH.load(std::sync::atomic::Ordering::SeqCst) == mute_epoch
            {
                match crate::unread::extract_mute_map(&mute_resp, crate::login::unix_now()) {
                    Some(mute_map) => {
                        let _ = gui_tx.send(GuiEvent::MuteSnapshotSynced {
                            account: uin,
                            epoch: activation_gen,
                            mute_map,
                        });
                    }
                    None => {
                        crate::logger::log_error(
                            "gui::mute_sync",
                            "getmute response missing chatEntries/groupChatEntries",
                        );
                    }
                }
            }
        }
        Err(err) => {
            crate::logger::log_error("gui::mute_sync", &format!("getmute failed: {err}"));
        }
    }
}

async fn sync_mute_snapshot_only_for_session(
    s: &Session,
    uin: &str,
    activation_gen: u64,
    gui_tx: &GuiTx,
    ctx: &egui::Context,
) -> bool {
    let mute_epoch = MUTE_SYNC_EPOCH.load(std::sync::atomic::Ordering::SeqCst);
    match crate::chat::get_mute_conversations(s).await {
        Ok(mute_resp) => {
            if let Some(code) = resp_error_code(&mute_resp) {
                crate::logger::log_error("gui::mute_sync", &format!("getmute error_code={code}"));
                return false;
            }
            if !session_matches_activation(s, uin, activation_gen) {
                return true;
            }
            if MUTE_SYNC_EPOCH.load(std::sync::atomic::Ordering::SeqCst) != mute_epoch {
                return false;
            }
            match crate::unread::extract_mute_map(&mute_resp, crate::login::unix_now()) {
                Some(mute_map) => {
                    let _ = gui_tx.send(GuiEvent::MuteSnapshotSynced {
                        account: uin.to_owned(),
                        epoch: activation_gen,
                        mute_map,
                    });
                    ctx.request_repaint();
                    true
                }
                None => {
                    crate::logger::log_error(
                        "gui::mute_sync",
                        "getmute response missing chatEntries/groupChatEntries",
                    );
                    false
                }
            }
        }
        Err(err) => {
            crate::logger::log_error("gui::mute_sync", &format!("getmute failed: {err}"));
            false
        }
    }
}

async fn resync_mute_snapshot_with_retry(
    s: &Session,
    uin: &str,
    activation_gen: u64,
    gui_tx: &GuiTx,
    ctx: &egui::Context,
) {
    for backoff_secs in [0u64, 2, 4] {
        if backoff_secs > 0 {
            tokio::time::sleep(std::time::Duration::from_secs(backoff_secs)).await;
        }
        if !session_matches_activation(s, uin, activation_gen) {
            return;
        }
        if sync_mute_snapshot_only_for_session(s, uin, activation_gen, gui_tx, ctx).await {
            return;
        }
    }
}

/// Which thread flag a [`run_thread_flag_mutation`] task mutates.
#[derive(Clone, Copy, Debug)]
enum ThreadFlagOp {
    Pin,
    MarkUnread,
    Hide,
}

impl ThreadFlagOp {
    /// GUI-facing identity of the flag, used by the reconcile event.
    const fn reconcile_kind(self) -> super::ThreadFlagKind {
        match self {
            Self::Pin => super::ThreadFlagKind::Pin,
            Self::MarkUnread => super::ThreadFlagKind::MarkUnread,
            Self::Hide => super::ThreadFlagKind::Hide,
        }
    }
}

/// Apply one pin/mark-unread/hide mutation and reconcile the GUI with server
/// truth, mirroring the mute-thread flow: run the mutation, check the server
/// `error_code`, refetch the flag's snapshot through its existing read path,
/// then emit `GuiEvent::ThreadFlagReconciled` carrying both the outcome and the
/// snapshot so the GUI can roll back an optimistic update and converge. A
/// confirmed write is re-asserted into the snapshot before it is sent, because
/// the refetch may still miss it (eventual consistency).
///
/// Hidden threads have no implemented read path yet: cmd 10048
/// `/api/hiddenconvers/get-all` is documented in `docs/re-notes/02_chat_data.md`
/// but its response shape is uncaptured, so for hide the mutation outcome
/// itself is the reconcile truth and the snapshot stays `None`.
async fn run_thread_flag_mutation(
    s: &Session,
    gui_tx: &GuiTx,
    ctx: &egui::Context,
    op: ThreadFlagOp,
    thread_id: String,
    is_group: bool,
    desired: bool,
    op_seq: u64,
) {
    let action_uin = s.login.as_ref().map(|l| l.uin.clone()).unwrap_or_default();
    let action_epoch = crate::account_manager::account_epoch();
    let result = match op {
        ThreadFlagOp::Pin => {
            crate::chat::update_pinned_conversation(s, &thread_id, is_group, desired).await
        }
        ThreadFlagOp::MarkUnread => {
            crate::chat::set_unread_mark(s, &thread_id, is_group, desired).await
        }
        ThreadFlagOp::Hide => {
            crate::chat::set_hidden_conversation(s, &thread_id, is_group, desired).await
        }
    };
    let (ok, error) = match result {
        Ok(resp) => match resp_error_code(&resp) {
            Some(code) => {
                crate::logger::log_error(
                    "gui::thread_flags",
                    &format!("{op:?} rejected with error_code={code}"),
                );
                (false, Some(format!("mã lỗi {code}")))
            }
            None => (true, None),
        },
        Err(err) => {
            crate::logger::log_error("gui::thread_flags", &format!("{op:?} failed: {err}"));
            (false, Some(err.to_string()))
        }
    };
    let mut snapshot = match op {
        ThreadFlagOp::Pin => match crate::chat::get_pinned(s).await {
            Ok(resp) => match crate::chat::parse_pinned_conversations_checked(&resp) {
                Some(ids) => Some(super::ThreadFlagSnapshot::Pinned(ids)),
                None => {
                    crate::logger::log_error(
                        "gui::thread_flags",
                        "pinconvers/list returned an error; keeping local pins",
                    );
                    None
                }
            },
            Err(err) => {
                crate::logger::log_error(
                    "gui::thread_flags",
                    &format!("pinconvers/list failed: {err}"),
                );
                None
            }
        },
        ThreadFlagOp::MarkUnread => match crate::unread::fetch_manual_unread_marks(s).await {
            Ok(marks) => Some(super::ThreadFlagSnapshot::ManualUnread(marks)),
            Err(err) => {
                crate::logger::log_error(
                    "gui::thread_flags",
                    &format!("getUnreadMark failed: {err}"),
                );
                None
            }
        },
        ThreadFlagOp::Hide => None,
    };
    if ok {
        match snapshot.as_mut() {
            Some(super::ThreadFlagSnapshot::Pinned(ids)) => {
                if desired {
                    if !ids.iter().any(|id| id == &thread_id) {
                        ids.push(thread_id.clone());
                    }
                } else {
                    ids.retain(|id| id != &thread_id);
                }
            }
            Some(super::ThreadFlagSnapshot::ManualUnread(marks)) => {
                if desired {
                    if !marks.iter().any(|m| m.thread_id == thread_id) {
                        marks.push(crate::unread::ManualUnreadMark {
                            thread_id: thread_id.clone(),
                            client_message_id: String::new(),
                            from_uid: String::new(),
                        });
                    }
                } else {
                    marks.retain(|m| m.thread_id != thread_id);
                }
            }
            None => {}
        }
    }
    if session_matches_activation(s, &action_uin, action_epoch) {
        let _ = gui_tx.send(GuiEvent::ThreadFlagReconciled {
            account: action_uin,
            epoch: action_epoch,
            kind: op.reconcile_kind(),
            thread_id,
            desired,
            ok,
            error,
            snapshot,
            op_seq,
        });
    }
    ctx.request_repaint();
}

static ARCHIVED_CHAT_VERSION: std::sync::atomic::AtomicI64 =
    std::sync::atomic::AtomicI64::new(0);
static ARCHIVED_STATUS_EPOCH: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static ARCHIVED_LIST_EPOCH: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
struct ArchivedResyncController {
    state: crate::chat::ArchivedResyncState,
    retry_abort: Option<tokio::task::AbortHandle>,
}

impl ArchivedResyncController {
    const fn new() -> Self {
        Self {
            state: crate::chat::ArchivedResyncState::new(),
            retry_abort: None,
        }
    }

    fn complete_external_snapshot(&mut self, activation_gen: u64, snapshot_version: i64) -> bool {
        let completed = self
            .state
            .complete_with_snapshot(activation_gen, snapshot_version, true);
        if completed {
            if let Some(handle) = self.retry_abort.take() {
                handle.abort();
            }
            self.state.cancel_active_retry(activation_gen);
        }
        completed
    }

    fn reset_for_activation(&mut self, activation_gen: u64) {
        if let Some(handle) = self.retry_abort.take() {
            handle.abort();
        }
        self.state.reset_for_activation(activation_gen);
    }
}

static ARCHIVED_RESYNC_CTRL: std::sync::Mutex<ArchivedResyncController> =
    std::sync::Mutex::new(ArchivedResyncController::new());

struct ArchivedStatusMutationCmd {
    uin: String,
    activation_gen: u64,
    enabled: bool,
    previous: bool,
    op_seq: u64,
}

struct ArchivedThreadMutationCmd {
    uin: String,
    activation_gen: u64,
    thread_id: String,
    is_group: bool,
    archive: bool,
    previous_archived: bool,
    version: i64,
    op_seq: u64,
}

fn reset_archived_chat_version() {
    ARCHIVED_STATUS_EPOCH.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    ARCHIVED_LIST_EPOCH.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    if let Ok(mut ctrl) = ARCHIVED_RESYNC_CTRL.lock() {
        ARCHIVED_CHAT_VERSION.store(0, std::sync::atomic::Ordering::SeqCst);
        ctrl.reset_for_activation(crate::account_manager::account_epoch());
    } else {
        ARCHIVED_CHAT_VERSION.store(0, std::sync::atomic::Ordering::SeqCst);
    }
}

fn active_session_uin(s: &Session) -> String {
    s.login
        .as_ref()
        .map(|l| l.uin.clone())
        .unwrap_or_default()
}

fn session_matches_activation(s: &Session, expected_uin: &str, expected_gen: u64) -> bool {
    let session_uin = active_session_uin(s);
    session_uin == expected_uin
        && crate::chat::matches_account_activation(
            expected_uin,
            expected_gen,
            &crate::account_manager::active_uin(),
            crate::account_manager::account_epoch(),
        )
}

async fn sync_archived_chat_status_for_session(
    s: &Session,
    gui_tx: &GuiTx,
    ctx: &egui::Context,
) {
    let uin = active_session_uin(s);
    let activation_gen = crate::account_manager::account_epoch();
    if !session_matches_activation(s, &uin, activation_gen) {
        return;
    }
    let start_epoch = ARCHIVED_STATUS_EPOCH.load(std::sync::atomic::Ordering::SeqCst);
    let status_res = tokio::time::timeout(
        Duration::from_secs(15),
        crate::chat::get_archived_chat_status(s),
    )
    .await;
    match status_res {
        Ok(Ok(Some(enabled))) => {
            let current_epoch = ARCHIVED_STATUS_EPOCH.load(std::sync::atomic::Ordering::SeqCst);
            if session_matches_activation(s, &uin, activation_gen)
                && crate::chat::is_archived_status_epoch_current(start_epoch, current_epoch)
            {
                let _ = gui_tx.send(GuiEvent::ArchivedChatStatusSynced {
                    uin,
                    activation_gen,
                    enabled,
                });
                ctx.request_repaint();
            }
        }
        Ok(Ok(None)) => {}
        Ok(Err(e)) => {
            crate::logger::log_error("gui::archived_status_sync", &e.to_string());
        }
        Err(_) => {
            crate::logger::log_error("gui::archived_status_sync", "request timed out");
        }
    }
}

async fn sync_archived_chat_list_for_session(
    s: &Session,
    gui_tx: &GuiTx,
    ctx: &egui::Context,
) {
    let uin = active_session_uin(s);
    let activation_gen = crate::account_manager::account_epoch();
    if !session_matches_activation(s, &uin, activation_gen) {
        return;
    }
    let start_epoch = ARCHIVED_LIST_EPOCH.load(std::sync::atomic::Ordering::SeqCst);
    let res = tokio::time::timeout(
        Duration::from_secs(15),
        crate::chat::get_archived_chat_list(s, 0),
    )
    .await;
    match res {
        Ok(Ok(snap)) => {
            let has_items = snap.items.is_some();
            let should_emit = {
                let Ok(mut ctrl) = ARCHIVED_RESYNC_CTRL.lock() else {
                    return;
                };
                if !session_matches_activation(s, &uin, activation_gen)
                    || ARCHIVED_LIST_EPOCH.load(std::sync::atomic::Ordering::SeqCst) != start_epoch
                {
                    false
                } else {
                    let cur_ver = ARCHIVED_CHAT_VERSION.load(std::sync::atomic::Ordering::SeqCst);
                    let pending_ver = ctrl.state.pending_version(activation_gen);
                    if !crate::chat::should_emit_archived_list_sync(
                        cur_ver,
                        pending_ver,
                        snap.version,
                        has_items,
                    ) {
                        false
                    } else {
                        ARCHIVED_CHAT_VERSION.fetch_max(
                            snap.version.max(0),
                            std::sync::atomic::Ordering::SeqCst,
                        );
                        if has_items {
                            ctrl.complete_external_snapshot(activation_gen, snap.version);
                        }
                        true
                    }
                }
            };
            if !should_emit {
                return;
            }
            let _ = gui_tx.send(GuiEvent::ArchivedChatListSynced {
                uin,
                activation_gen,
                items: snap.items,
                version: snap.version,
            });
            ctx.request_repaint();
        }
        Ok(Err(e)) => {
            crate::logger::log_error("gui::archived_list_sync", &e.to_string());
        }
        Err(_) => {
            crate::logger::log_error("gui::archived_list_sync", "request timed out");
        }
    }
}

fn schedule_archived_resync_retry(
    s: &Session,
    uin: &str,
    activation_gen: u64,
    required_version: i64,
    gui_tx: &GuiTx,
    ctx: &egui::Context,
) {
    let retry_id = ARCHIVED_RESYNC_CTRL.lock().ok().and_then(|mut ctrl| {
        if !session_matches_activation(s, uin, activation_gen) {
            return None;
        }
        ctrl.state.mark_pending(required_version, activation_gen)
    });
    let Some(retry_id) = retry_id else {
        return;
    };
    let s_clone = s.clone();
    let uin_clone = uin.to_string();
    let gui_tx_clone = gui_tx.clone();
    let ctx_clone = ctx.clone();
    let handle = tokio::spawn(async move {
        let delays = [1u64, 2, 4, 8, 15];
        for delay_secs in delays {
            tokio::time::sleep(Duration::from_secs(delay_secs)).await;
            if !session_matches_activation(&s_clone, &uin_clone, activation_gen) {
                break;
            }
            let still_pending = ARCHIVED_RESYNC_CTRL
                .lock()
                .ok()
                .and_then(|ctrl| ctrl.state.pending_version(activation_gen))
                .is_some();
            if !still_pending {
                break;
            }
            let start_epoch = ARCHIVED_LIST_EPOCH.load(std::sync::atomic::Ordering::SeqCst);
            let res = tokio::time::timeout(
                Duration::from_secs(15),
                crate::chat::get_archived_chat_list(&s_clone, 0),
            )
            .await;
            if let Ok(Ok(snap)) = res {
                enum RetryOutcome {
                    Break,
                    Continue,
                    Emit {
                        items: Vec<crate::chat::ArchivedChatItem>,
                        snapshot_version: i64,
                        completed: bool,
                    },
                }
                let outcome = {
                    let Ok(mut ctrl) = ARCHIVED_RESYNC_CTRL.lock() else {
                        break;
                    };
                    if !session_matches_activation(&s_clone, &uin_clone, activation_gen) {
                        RetryOutcome::Break
                    } else if ARCHIVED_LIST_EPOCH.load(std::sync::atomic::Ordering::SeqCst)
                        != start_epoch
                    {
                        RetryOutcome::Continue
                    } else if let Some(cur_pending) = ctrl.state.pending_version(activation_gen) {
                        let min_ver = cur_pending.max(
                            ARCHIVED_CHAT_VERSION.load(std::sync::atomic::Ordering::SeqCst),
                        );
                        match crate::chat::evaluate_archived_resync_snapshot(min_ver, snap) {
                            crate::chat::ArchivedResyncEval::Apply {
                                items,
                                snapshot_version,
                            } => {
                                ARCHIVED_CHAT_VERSION.fetch_max(
                                    snapshot_version.max(0),
                                    std::sync::atomic::Ordering::SeqCst,
                                );
                                let completed = ctrl.state.complete_with_snapshot(
                                    activation_gen,
                                    snapshot_version,
                                    true,
                                );
                                RetryOutcome::Emit {
                                    items,
                                    snapshot_version,
                                    completed,
                                }
                            }
                            crate::chat::ArchivedResyncEval::StillPending => RetryOutcome::Continue,
                        }
                    } else {
                        RetryOutcome::Break
                    }
                };
                match outcome {
                    RetryOutcome::Break => break,
                    RetryOutcome::Continue => continue,
                    RetryOutcome::Emit {
                        items,
                        snapshot_version,
                        completed,
                    } => {
                        let _ = gui_tx_clone.send(GuiEvent::ArchivedChatListSynced {
                            uin: uin_clone.clone(),
                            activation_gen,
                            items: Some(items),
                            version: snapshot_version,
                        });
                        ctx_clone.request_repaint();
                        if completed {
                            break;
                        }
                    }
                }
            } else if !session_matches_activation(&s_clone, &uin_clone, activation_gen) {
                break;
            }
        }
        if let Ok(mut ctrl) = ARCHIVED_RESYNC_CTRL.lock() {
            if ctrl.state.finish_retry_loop(activation_gen, retry_id) {
                ctrl.retry_abort = None;
            }
        }
    });
    if let Ok(mut ctrl) = ARCHIVED_RESYNC_CTRL.lock() {
        if ctrl.state.active_retry_id(activation_gen) == Some(retry_id) {
            ctrl.retry_abort = Some(handle.abort_handle());
        } else {
            handle.abort();
        }
    }
}

fn spawn_archived_chat_sync_for_session(s: &Session, gui_tx: &GuiTx, ctx: &egui::Context) {
    let s_clone = s.clone();
    let gui_tx_clone = gui_tx.clone();
    let ctx_clone = ctx.clone();
    tokio::spawn(async move {
        tokio::join!(
            sync_archived_chat_status_for_session(&s_clone, &gui_tx_clone, &ctx_clone),
            sync_archived_chat_list_for_session(&s_clone, &gui_tx_clone, &ctx_clone),
        );
    });
}

fn dispatch_archived_control_events(
    archived_evs: Vec<crate::chat::ArchivedChatControlEvent>,
    status_evs: Vec<crate::chat::ArchivedChatStatusEvent>,
    s_snap: &Session,
    activation_gen: u64,
    gui_tx: &GuiTx,
    ctx: &egui::Context,
) {
    let uin = active_session_uin(s_snap);
    if !session_matches_activation(s_snap, &uin, activation_gen) {
        return;
    }
    let mut needs_list_sync = false;
    if let Some(last_status) = status_evs.last() {
        ARCHIVED_STATUS_EPOCH.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let _ = gui_tx.send(GuiEvent::ArchivedChatStatusSynced {
            uin,
            activation_gen,
            enabled: last_status.enabled,
        });
        ctx.request_repaint();
        if last_status.enabled {
            needs_list_sync = true;
        }
    }
    if !archived_evs.is_empty() {
        let max_ver = archived_evs.iter().map(|e| e.version).max().unwrap_or(0);
        let local_ver = ARCHIVED_CHAT_VERSION.load(std::sync::atomic::Ordering::SeqCst);
        let resync_pending = ARCHIVED_RESYNC_CTRL
            .lock()
            .ok()
            .and_then(|ctrl| ctrl.state.pending_version(activation_gen))
            .is_some();
        if max_ver > local_ver || local_ver == 0 || max_ver == 0 || resync_pending {
            needs_list_sync = true;
        }
    }
    if needs_list_sync {
        let s_clone = s_snap.clone();
        let gui_tx_clone = gui_tx.clone();
        let ctx_clone = ctx.clone();
        tokio::spawn(async move {
            sync_archived_chat_list_for_session(&s_clone, &gui_tx_clone, &ctx_clone).await;
        });
    }
}

/// Immediately decode any disk-cached sticker thumbnails (`<media cache>/stk_{cid}_{sid}.png`)
/// and push `GuiEvent::StickerImageReady` *before* sending sticker list metadata, returning any
/// missing `(key, url, cache_path)` entries for concurrent network prefetching.
pub(super) fn preload_disk_sticker_thumbnails(
    items: &[crate::chat::StickerItem],
    gui_tx: &GuiTx,
    limit: usize,
) -> Vec<(String, String, std::path::PathBuf)> {
    let cache_dir = crate::account_manager::ensure_media_cache_dir();

    let mut missing = Vec::new();
    for item in items.iter().take(limit) {
        let key = format!("stk_{}_{}", item.cate_id, item.sticker_id);
        let cache_path = cache_dir.join(format!("{key}.png"));
        if let Ok(disk_bytes) = std::fs::read(&cache_path) {
            if let Ok(dyn_img) = image::load_from_memory(&disk_bytes) {
                let rgba = dyn_img.to_rgba8();
                let size = [rgba.width() as usize, rgba.height() as usize];
                let pixels = rgba.as_flat_samples();
                let color_img = egui::ColorImage::from_rgba_unmultiplied(size, pixels.as_slice());
                let _ = gui_tx.send(GuiEvent::StickerImageReady {
                    key,
                    image: color_img,
                });
                continue;
            } else {
                let _ = std::fs::remove_file(&cache_path);
            }
        }
        let url = if item.cate_id == 0 && (1..=30).contains(&item.sticker_id) {
            format!(
                "https://stc-chat.zdn.vn/images/stickers/default/thumb/{}.png",
                item.sticker_id
            )
        } else {
            format!(
                "https://api.zaloapp.com/api/emoticon/sticker/webpc?eid={}&size=130",
                item.sticker_id
            )
        };
        missing.push((key, url, cache_path));
    }
    missing
}

/// Concurrently download, cache, and decode missing sticker thumbnails so the popover and search
/// grid render smoothly without waiting for frame-by-frame lazy requests.
async fn prefetch_missing_sticker_thumbnails(
    http: &reqwest::Client,
    missing: Vec<(String, String, std::path::PathBuf)>,
    gui_tx: &GuiTx,
    egui_ctx: &egui::Context,
) {
    if missing.is_empty() {
        return;
    }
    let futs = missing.into_iter().map(|(key, url, cache_path)| {
        let client = http.clone();
        let tx = gui_tx.clone();
        let ctx = egui_ctx.clone();
        async move {
            if !crate::chat::is_safe_external_image_url(&url) {
                return;
            }
            if let Ok(resp) = crate::chat::fetch_sender_url_manual_redirects(
                &client,
                &url,
                std::time::Duration::from_secs(35),
                &[],
            )
            .await
            {
                if let Ok(vec) =
                    crate::media_resources::read_bounded_response(
                        resp,
                        crate::media_resources::PREVIEW_LIMIT,
                    )
                    .await
                {
                    if let Ok(dyn_img) = image::load_from_memory(&vec) {
                        let _ = std::fs::write(&cache_path, &vec);
                        let rgba = dyn_img.to_rgba8();
                        let size = [rgba.width() as usize, rgba.height() as usize];
                        let pixels = rgba.as_flat_samples();
                        let color_img =
                            egui::ColorImage::from_rgba_unmultiplied(size, pixels.as_slice());
                        let _ = tx.send(GuiEvent::StickerImageReady {
                            key,
                            image: color_img,
                        });
                        ctx.request_repaint();
                    }
                }
            }
        }
    });
    futures_util::future::join_all(futs).await;
}

/// Abort any in-flight QR or password login background task.
fn abort_pending_login_tasks(
    current_qr_task: &mut Option<tokio::task::JoinHandle<()>>,
    current_password_task: &mut Option<tokio::task::JoinHandle<()>>,
) {
    if let Some(task) = current_qr_task.take() {
        task.abort();
    }
    if let Some(task) = current_password_task.take() {
        task.abort();
    }
}

/// Clear in-memory thread caches, history sync state, and legacy root caches under `data_dir`.
fn clear_thread_and_legacy_caches_in(data_dir: &std::path::Path) {
    if let Ok(mut kt) = KNOWN_THREADS.lock() {
        *kt = (String::new(), 0, Vec::new());
    }
    if let Ok(mut vt) = VANISH_THREADS.lock() {
        *vt = (String::new(), 0, Vec::new());
    }
    crate::history_sync::reset_for_account_switch();
    crate::account_manager::remove_legacy_shared_caches_in(data_dir);
}

/// Clear in-memory thread caches, history sync state, legacy root caches, and poll cursors.
async fn reset_poll_and_thread_caches(
    poll_state: &tokio::sync::Mutex<crate::chat::PollState>,
    ctrl_poll_state: &tokio::sync::Mutex<crate::call::CtrlPollState>,
) {
    clear_thread_and_legacy_caches_in(std::path::Path::new("."));
    bump_poll_reset_epoch();
    {
        let mut ps = poll_state.lock().await;
        *ps = crate::chat::PollState::default();
    }
    {
        let mut cps = ctrl_poll_state.lock().await;
        *cps = crate::call::CtrlPollState::default();
    }
}

/// Reset worker session state, cached thread lists, legacy root caches, and poll cursors.
async fn reset_worker_session_state(
    session: &tokio::sync::Mutex<Session>,
    poll_state: &tokio::sync::Mutex<crate::chat::PollState>,
    ctrl_poll_state: &tokio::sync::Mutex<crate::call::CtrlPollState>,
) {
    reset_archived_chat_version();
    {
        let mut s = session.lock().await;
        s.logout();
    }
    reset_poll_and_thread_caches(poll_state, ctrl_poll_state).await;
}

/// Clear call session, caches, active identity, memory session, and disk credentials under
/// `data_dir`, then emit `GuiEvent::ForgotLockSignedOut` immediately without waiting on
/// 35-second HTTP long-poll mutexes.
#[allow(clippy::too_many_arguments)]
async fn forget_lock_and_sign_out_all_in(
    data_dir: &std::path::Path,
    current_qr_task: &mut Option<tokio::task::JoinHandle<()>>,
    current_password_task: &mut Option<tokio::task::JoinHandle<()>>,
    call_bridge: &crate::call::CallBridge,
    session: &tokio::sync::Mutex<Session>,
    poll_state: &std::sync::Arc<tokio::sync::Mutex<crate::chat::PollState>>,
    ctrl_poll_state: &std::sync::Arc<tokio::sync::Mutex<crate::call::CtrlPollState>>,
    gui_tx: &GuiTx,
    egui_ctx: &egui::Context,
) {
    QR_LOGIN_ACTIVE.store(false, std::sync::atomic::Ordering::SeqCst);
    abort_pending_login_tasks(current_qr_task, current_password_task);
    clear_thread_and_legacy_caches_in(data_dir);
    call_bridge.end_call();
    crate::account_manager::set_active_uin("");
    reset_archived_chat_version();
    {
        let mut s = session.lock().await;
        s.logout();
    }
    let _ = crate::account_manager::wipe_all_saved_session_credentials_in(data_dir);
    crate::background_accounts::request_reconcile();

    let reset_epoch = bump_poll_reset_epoch();
    let poll_cleared = if let Ok(mut ps) = poll_state.try_lock() {
        *ps = crate::chat::PollState::default();
        true
    } else {
        false
    };
    let ctrl_cleared = if let Ok(mut cps) = ctrl_poll_state.try_lock() {
        *cps = crate::call::CtrlPollState::default();
        true
    } else {
        false
    };
    if !poll_cleared || !ctrl_cleared {
        let poll_clone = std::sync::Arc::clone(poll_state);
        let ctrl_clone = std::sync::Arc::clone(ctrl_poll_state);
        tokio::spawn(async move {
            if !poll_cleared {
                let mut ps = poll_clone.lock().await;
                if current_poll_reset_epoch() == reset_epoch {
                    *ps = crate::chat::PollState::default();
                }
            }
            if !ctrl_cleared {
                let mut cps = ctrl_clone.lock().await;
                if current_poll_reset_epoch() == reset_epoch {
                    *cps = crate::call::CtrlPollState::default();
                }
            }
        });
    }

    let _ = gui_tx.send(GuiEvent::ForgotLockSignedOut);
    egui_ctx.request_repaint();
}

/// Clear active call, caches, identity, in-memory session, and disk credentials, then emit
/// `GuiEvent::ForgotLockSignedOut` without blocking behind long-poll mutexes.
#[allow(clippy::too_many_arguments)]
async fn forget_lock_and_sign_out_all(
    current_qr_task: &mut Option<tokio::task::JoinHandle<()>>,
    current_password_task: &mut Option<tokio::task::JoinHandle<()>>,
    call_bridge: &crate::call::CallBridge,
    session: &tokio::sync::Mutex<Session>,
    poll_state: &std::sync::Arc<tokio::sync::Mutex<crate::chat::PollState>>,
    ctrl_poll_state: &std::sync::Arc<tokio::sync::Mutex<crate::call::CtrlPollState>>,
    gui_tx: &GuiTx,
    egui_ctx: &egui::Context,
) {
    forget_lock_and_sign_out_all_in(
        std::path::Path::new("."),
        current_qr_task,
        current_password_task,
        call_bridge,
        session,
        poll_state,
        ctrl_poll_state,
        gui_tx,
        egui_ctx,
    )
    .await;
}

#[cfg(windows)]
pub enum SettingsRequest {
    Save(String),
    Flush,
}

#[cfg(windows)]
static SETTINGS_TX: std::sync::OnceLock<std::sync::mpsc::Sender<SettingsRequest>> =
    std::sync::OnceLock::new();

#[cfg(windows)]
pub fn save_app_settings_with(
    slot: &std::sync::OnceLock<std::sync::mpsc::Sender<SettingsRequest>>,
    json: String,
    fallback_path: &std::path::Path,
) {
    let mut unsent_json = Some(json);
    if let Some(tx) = slot.get() {
        if let Some(payload) = unsent_json.take() {
            match tx.send(SettingsRequest::Save(payload)) {
                Ok(()) => return,
                Err(std::sync::mpsc::SendError(SettingsRequest::Save(returned))) => {
                    unsent_json = Some(returned);
                }
                Err(_) => {}
            }
        }
    }
    if let Some(payload) = unsent_json {
        if let Err(err) = crate::data_dir::write_private_atomic(fallback_path, payload.as_bytes()) {
            crate::logger::log_error("gui::save_app_settings", &err.to_string());
        }
    }
}

/// Queue a complete settings snapshot for ordered persistence on Windows.
#[cfg(windows)]
pub(super) fn save_app_settings(json: String) {
    save_app_settings_with(&SETTINGS_TX, json, std::path::Path::new("app_settings.json"));
}

#[cfg(windows)]
pub fn flush_app_settings_with(
    slot: &std::sync::OnceLock<std::sync::mpsc::Sender<SettingsRequest>>,
) -> bool {
    slot.get()
        .is_some_and(|tx| tx.send(SettingsRequest::Flush).is_ok())
}

/// Request an acknowledgment after the settings writer drains its queued saves.
#[cfg(windows)]
pub(super) fn flush_app_settings() -> bool {
    flush_app_settings_with(&SETTINGS_TX)
}

#[cfg(windows)]
pub fn write_app_settings(
    requests: std::sync::mpsc::Receiver<SettingsRequest>,
    gui_tx: GuiTx,
    path: &std::path::Path,
) {
    for request in requests {
        match request {
            SettingsRequest::Save(json) => {
                if crate::data_dir::write_private_atomic(path, json.as_bytes()).is_err() {
                    crate::logger::log_error("gui::save_app_settings", "Could not persist settings");
                    let _ = gui_tx.send(GuiEvent::SettingsSaveFailed);
                }
            }
            SettingsRequest::Flush => {
                let _ = gui_tx.send(GuiEvent::SettingsFlushed);
                break;
            }
        }
    }
}

#[cfg(windows)]
pub fn start_settings_writer_with(
    slot: &std::sync::OnceLock<std::sync::mpsc::Sender<SettingsRequest>>,
    gui_tx: &GuiTx,
    path: std::path::PathBuf,
) {
    if slot.get().is_some() {
        return;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let writer_tx = gui_tx.clone();
    match std::thread::Builder::new()
        .name("zalo-settings".into())
        .spawn(move || write_app_settings(rx, writer_tx, &path))
    {
        Ok(_) => {
            let _ = slot.set(tx);
        }
        Err(err) => {
            crate::logger::log_error("gui::start_settings_writer", &err.to_string());
            let _ = gui_tx.send(GuiEvent::SettingsSaveFailed);
        }
    }
}

/// Start the Windows settings writer once at GUI startup; subsequent calls are no-ops.
#[cfg(windows)]
pub(super) fn start_settings_writer(gui_tx: &GuiTx) {
    start_settings_writer_with(
        &SETTINGS_TX,
        gui_tx,
        std::path::PathBuf::from("app_settings.json"),
    );
}

/// Run the sidebar's advanced message search against `uin`'s SQLite.
///
/// Called on the blocking pool only. An unsafe account id, an empty/constraint-
/// free query, an unopenable DB or a query error yields no hits: the sidebar
/// keeps its in-RAM matches in every one of those cases.
fn search_stored_messages(uin: &str, query: &str, limit: usize) -> Vec<crate::ipc::SearchHit> {
    if !crate::account_manager::is_safe_uin(uin) {
        return Vec::new();
    }
    let parsed = crate::store::parse_search_query(query);
    let has_constraint = parsed.from.is_some()
        || parsed.in_thread.is_some()
        || !parsed.has.is_empty()
        || parsed.before_ms.is_some()
        || parsed.after_ms.is_some()
        || parsed.is_starred
        || parsed.is_pinned
        || !parsed.phrases.is_empty()
        || !parsed.hashtags.is_empty()
        || !parsed.words.is_empty();
    if !has_constraint {
        return Vec::new();
    }
    let db = crate::store::db_path_for_account(uin);
    let Ok(store) = crate::store::MessageStore::open_no_migrate(&db) else {
        return Vec::new();
    };
    store
        .search_messages_advanced(&parsed, limit)
        .unwrap_or_default()
        .into_iter()
        .map(|m| crate::ipc::SearchHit {
            thread_id: m.thread_id,
            text: m.text,
            ts: m.ts,
        })
        .collect()
}

fn load_available_gui_threads(uin: &str, cloud_id: &str, gui_tx: &GuiTx) -> Vec<Thread> {
    let threads = match crate::chat::load_gui_thread_summaries(uin, cloud_id) {
        Ok(threads) => threads,
        Err(_) => {
            let _ = gui_tx.send(GuiEvent::StatusUpdate(
                "Không đọc được bản lưu hội thoại. Đang dùng lịch sử SQLite.".to_string(),
            ));
            let mut threads = Vec::new();
            crate::chat::with_account_storage_lock(|| {
                let path = crate::store::db_path_for_account(uin);
                if let Ok(mut store) = crate::store::MessageStore::open(&path) {
                    if store.ensure_storage_owner(uin).is_ok() {
                        let _ = store.hydrate_gui_thread_summaries(&mut threads, cloud_id);
                    }
                }
            });
            threads
        }
    };
    // Quarantine notices are process-local: forward them over the worker bridge
    // as well so a GUI attached by IPC sees them; the TUI keeps its local drain.
    for notice in crate::chat::take_snapshot_notices() {
        let _ = gui_tx.send(GuiEvent::StatusUpdate(notice));
    }
    threads
}

fn load_hydrated_threads_for_account(uin: &str, limit_per_thread: usize) -> Vec<Thread> {
    if !crate::account_manager::is_safe_uin(uin) {
        return Vec::new();
    }
    crate::chat::with_account_storage_lock(|| {
        let mut threads = crate::chat::load_threads_cache_for(uin);
        let path = crate::store::db_path_for_account(uin);
        if let Ok(mut store) = crate::store::MessageStore::open(&path) {
            if store.ensure_storage_owner(uin).is_ok() {
                let _ = store.hydrate_threads(&mut threads, limit_per_thread);
            }
        }
        threads
    })
}

pub(crate) use crate::chat::{
    append_failed_send_bubbles, edit_pending_outbox_key, edit_recalled_outbox_key,
    extract_msg_id, forward_outbox_key, forward_source_from_bubble, forward_source_marker,
    is_edit_pending_outbox_text, parse_outbox_retry_key, quote_outbox_key, sticker_outbox_ref,
    OutboxRetryKey,
};

/// Database path for durable outbox rows, only for a valid account id.
fn outbox_db(uin: &str) -> Option<String> {
    crate::account_manager::is_safe_uin(uin).then(|| crate::store::db_path_for_account(uin))
}

/// Client id for one send attempt: a retry keeps the stored id, a fresh send allocates one.
fn send_client_id(retry_cli: Option<&str>) -> u64 {
    retry_cli
        .and_then(|cli| cli.parse::<u64>().ok())
        .unwrap_or_else(crate::chat::next_client_message_id)
}

/// Whether outbound seen receipts are blocked.
///
/// The GUI process mirrors the setting into a live atomic switch, but the
/// headless daemon never runs that mirror, so it must read the persisted
/// settings or a blocked account would still send seen receipts there. The
/// atomic stays in the check so a just-toggled, not-yet-saved switch still
/// blocks in the GUI process.
fn seen_blocked() -> bool {
    crate::session::privacy_blocker_state().2 || super::AppSettings::load().block_seen
}

/// Run one durable-outbox operation on the blocking pool, never on the UI thread.
async fn outbox_store<T, F>(db: String, work: F) -> Option<T>
where
    T: Send + 'static,
    F: FnOnce(&mut crate::store::MessageStore) -> anyhow::Result<T> + Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        let mut store = crate::store::MessageStore::open(&db).ok()?;
        work(&mut store).ok()
    })
    .await
    .ok()
    .flatten()
}

/// Queue one outbox row and mark it in flight before the network attempt.
///
/// A missing database (no valid account yet) simply skips persistence; the
/// send still proceeds, matching the text and media paths.
async fn outbox_begin(db: Option<&String>, row: crate::store::PendingSend) {
    let Some(db) = db else {
        return;
    };
    let _ = outbox_store(db.clone(), move |store| {
        store.queue_pending_send_sending(&row)
    })
    .await;
}

/// Terminal outbox outcome: success removes the row, failure keeps it with the error.
async fn outbox_finish(db: Option<&String>, cli_msg_id: &str, error: Option<&str>) {
    let Some(db) = db else {
        return;
    };
    let cli_msg_id = cli_msg_id.to_string();
    let error = error.map(str::to_string);
    let _ = outbox_store(db.clone(), move |store| match error {
        Some(error) => store.mark_pending_send_failed(&cli_msg_id, &error),
        None => store.clear_pending_send(&cli_msg_id),
    })
    .await;
}

/// Record that an edit's recall succeeded by retargeting its staged row.
///
/// After this rewrite the row's body may be retried as a plain send; before
/// it, the row is inert. A missing database simply skips persistence.
async fn outbox_mark_edit_recalled(db: Option<&String>, cli_msg_id: &str, recalled_key: &str) {
    let Some(db) = db else {
        return;
    };
    let cli_msg_id = cli_msg_id.to_string();
    let recalled_key = recalled_key.to_string();
    let _ = outbox_store(db.clone(), move |store| {
        store.retarget_pending_send_text(&cli_msg_id, &recalled_key)
    })
    .await;
}

/// What the edit handler may do once the recall attempt has settled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EditRecallDecision {
    /// The recall failed: delete the staged row, send nothing, touch no bubble.
    Abort,
    /// The original is gone (or was local-only): send the replacement text.
    Proceed,
}

/// Decide an edit's next step from the recall outcome.
///
/// A failed recall aborts the whole edit so the sender and the recipient
/// never diverge into an edited bubble here and the original there.
pub(super) fn edit_recall_decision(recall_failed: bool) -> EditRecallDecision {
    if recall_failed {
        EditRecallDecision::Abort
    } else {
        EditRecallDecision::Proceed
    }
}

/// Media reference stored for a contact-card outbox row.
fn contact_card_outbox_ref(contact_uid: &str) -> String {
    format!("contact:{}", contact_uid.trim())
}
/// Media reference stored for a GIF outbox row (diagnostic, like stickers).
fn gif_outbox_ref(gif: &crate::chat::GifItem) -> String {
    crate::chat::send_reservation_key_gif(&gif.id, &gif.href)
}

/// Client id reserved for a voice outbox row.
///
/// Retry payload cannot be retained: [`crate::chat::send_voice_message`]
/// allocates its own client id internally and the temporary recording is
/// deleted after the attempt (success or failure, by privacy design), so this
/// row is diagnostic only and can never be replayed from the outbox. It is a
/// `Media` row, so startup surfacing excludes it from the user-facing
/// unresolved count while keeping the row itself for diagnostics.
fn voice_outbox_client_id() -> String {
    crate::chat::next_client_message_id().to_string()
}

/// Flush the durable seen outbox: one coalesced mark per thread, cleared only on ack.
///
/// A failed send keeps its row (with the error) so the next flush retries it, and a newer
/// mark queued meanwhile coalesces to a greater id instead of being lost. The active
/// account and epoch are rechecked per row so an account switch mid-flush stops the
/// remaining marks instead of sending them under the new session.
async fn flush_seen_outbox(
    session: std::sync::Arc<tokio::sync::Mutex<Session>>,
    uin: String,
) {
    if !crate::account_manager::is_safe_uin(&uin) {
        return;
    }
    let Some(db) = outbox_db(&uin) else {
        return;
    };
    let rows = {
        let db = db.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<crate::store::PendingSend>> {
            let store = crate::store::MessageStore::open(&db)?;
            store.pending_seen_marks()
        })
        .await
        .ok()
        .and_then(|res| res.ok())
        .unwrap_or_default()
    };
    if rows.is_empty() {
        return;
    }
    if !crate::store::seen_queue_allowed(seen_blocked()) {
        return;
    }
    let epoch = crate::account_manager::account_epoch();
    let s = session.lock().await.clone();
    if !session_matches_activation(&s, &uin, epoch) {
        return;
    }
    for row in rows {
        if row.last_msg_id.is_empty() {
            continue;
        }
        let s = session.lock().await.clone();
        if !session_matches_activation(&s, &uin, epoch) {
            return;
        }
        match crate::chat::send_seen_v2(&s, &row.thread_id, row.is_group, &row.last_msg_id).await {
            Ok(_) => {
                let (db, thread, acked) =
                    (db.clone(), row.thread_id.clone(), row.last_msg_id.clone());
                let _ = tokio::task::spawn_blocking(move || -> anyhow::Result<bool> {
                    let mut store = crate::store::MessageStore::open(&db)?;
                    store.ack_seen_mark(&thread, &acked)
                })
                .await;
            }
            Err(e) => {
                let (db, thread, err) = (db.clone(), row.thread_id.clone(), e.to_string());
                let _ = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                    let mut store = crate::store::MessageStore::open(&db)?;
                    store.mark_seen_failed(&thread, &err)
                })
                .await;
            }
        }
    }
}

/// Membership delta `(added_friends, removed_friends, added_groups, removed_groups)`.
type RosterDelta = (Vec<String>, Vec<String>, Vec<String>, Vec<String>);

/// One diff-only roster resync: fetch membership ids through the existing roster
/// calls, diff them against the SQLite roster cache, persist only the deltas, and
/// emit `RosterUpdated` so the GUI refreshes contacts/thread-list caches.
///
/// Only membership ids are compared: display-name/avatar freshness belongs to the
/// profile loop, so profile-only differences never produce a delta here.
async fn resync_roster_once(s: Session, gui_tx: GuiTx) -> bool {
    let uin = active_session_uin(&s);
    if uin.is_empty() {
        return false;
    }
    let epoch = crate::account_manager::account_epoch();
    let (fetched_friends, fetched_groups) = match crate::chat::fetch_roster_ids(&s).await {
        Ok(ids) => ids,
        Err(e) => {
            crate::logger::log_error("gui::roster_resync", &e.to_string());
            return false;
        }
    };
    if fetched_friends.is_empty() && fetched_groups.is_empty() {
        return true;
    }
    let db_path = crate::store::db_path_for_account(&uin);
    let store_uin = uin.clone();
    let persisted = tokio::task::spawn_blocking(move || {
        crate::chat::with_account_storage_lock(
            || -> anyhow::Result<RosterDelta> {
                let mut store = crate::store::MessageStore::open(&db_path)?;
                store.ensure_storage_owner(&store_uin)?;
                let (cached_friends, cached_groups) = store.roster_cache_load();
                let (added_friends, removed_friends) =
                    crate::chat::roster_membership_delta(&cached_friends, &fetched_friends);
                let (added_groups, removed_groups) =
                    crate::chat::roster_membership_delta(&cached_groups, &fetched_groups);
                store.roster_cache_apply(
                    &added_friends,
                    &removed_friends,
                    &added_groups,
                    &removed_groups,
                )?;
                Ok((added_friends, removed_friends, added_groups, removed_groups))
            },
        )
    })
    .await;
    let Ok(Ok((added_friends, removed_friends, added_groups, removed_groups))) = persisted else {
        return false;
    };
    if !added_friends.is_empty()
        || !removed_friends.is_empty()
        || !added_groups.is_empty()
        || !removed_groups.is_empty()
    {
        if session_matches_activation(&s, &uin, epoch) {
            let _ = gui_tx.send(GuiEvent::RosterUpdated {
                account: uin,
                epoch,
                added_friends,
                removed_friends,
                added_groups,
                removed_groups,
            });
        }
    }
    true
}

/// Warm the camera readiness cache on the worker's blocking pool; the UI only reads it.
///
/// Remote-viewer mode has no local worker runtime, so a plain thread does the probe there.
pub fn warm_camera_readiness(repaint: Option<egui::Context>) {
    let task = move || {
        crate::gui::warm_camera_readiness_now();
        if let Some(ctx) = repaint {
            ctx.request_repaint();
        }
    };
    match WORKER_RUNTIME.get() {
        Some(handle) => {
            drop(handle.spawn_blocking(task));
        }
        None => {
            let _ = std::thread::Builder::new()
                .name("camera-readiness-warm".into())
                .spawn(task);
        }
    }
}

pub(super) fn spawn_session_worker(
    session: Session,
    gui_tx: GuiTx,
    egui_ctx: egui::Context,
    external_app_locked: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel::<WorkerCmd>();
    let _ = WORKER_TX.set(cmd_tx);
    #[cfg(windows)]
    start_settings_writer(&gui_tx);

    let startup_uin = session
        .login
        .as_ref()
        .map(|login| login.uin.clone())
        .unwrap_or_default();
    let session = std::sync::Arc::new(tokio::sync::Mutex::new(session));
    let poll_state =
        std::sync::Arc::new(tokio::sync::Mutex::new(crate::chat::PollState::default()));
    let ctrl_poll_state = std::sync::Arc::new(tokio::sync::Mutex::new(
        crate::call::CtrlPollState::default(),
    ));
    let map_http_client = crate::location::build_map_http_client().ok();
    let map_tile_sem = std::sync::Arc::new(tokio::sync::Semaphore::new(
        crate::media_resources::ACTIVE_JOBS,
    ));

    let gui_tx_spawn_err = gui_tx.clone();
    if let Err(err) = std::thread::Builder::new()
        .name("zalo-worker".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(err) => {
                    let _ = gui_tx.send(GuiEvent::StatusUpdate(format!(
                        "Không thể khởi tạo runtime nền: {err}"
                    )));
                    return;
                }
            };
            let _ = WORKER_RUNTIME.set(rt.handle().clone());
            warm_camera_readiness(Some(egui_ctx.clone()));

            rt.block_on(async move {
                if crate::account_manager::is_safe_uin(&startup_uin) {
                    let uin = startup_uin;
                    let _ = tokio::task::spawn_blocking(move || {
                        if let Err(error) =
                            crate::account_manager::finalize_interrupted_local_data_wipe(&uin)
                        {
                            crate::logger::log_error(
                                "gui::worker::finalize_local_data_wipe",
                                &error.to_string(),
                            );
                        }
                    })
                    .await;
                }
                let (archived_status_tx, archived_status_rx) =
                    tokio::sync::mpsc::unbounded_channel::<ArchivedStatusMutationCmd>();
                let (archived_update_tx, archived_update_rx) =
                    tokio::sync::mpsc::unbounded_channel::<ArchivedThreadMutationCmd>();
                {
                    let session_status = session.clone();
                    let gui_tx_status = gui_tx.clone();
                    let ctx_status = egui_ctx.clone();
                    tokio::spawn(crate::chat::process_fifo_channel(
                        archived_status_rx,
                        move |cmd| {
                            let session_clone = session_status.clone();
                            let gui_tx_clone = gui_tx_status.clone();
                            let ctx_clone = ctx_status.clone();
                            async move {
                                let s = session_clone.lock().await.clone();
                                if !session_matches_activation(&s, &cmd.uin, cmd.activation_gen) {
                                    return;
                                }
                                let res = tokio::time::timeout(
                                    Duration::from_secs(20),
                                    crate::chat::update_archived_chat_status(&s, cmd.enabled),
                                )
                                .await
                                .unwrap_or_else(|_| Err(anyhow::anyhow!("hết thời gian chờ")));
                                if !session_matches_activation(&s, &cmd.uin, cmd.activation_gen) {
                                    return;
                                }
                                match res {
                                    Ok(()) => {
                                        ARCHIVED_STATUS_EPOCH
                                            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                        let _ = gui_tx_clone.send(
                                            GuiEvent::ArchivedChatStatusUpdated {
                                                uin: cmd.uin,
                                                activation_gen: cmd.activation_gen,
                                                enabled: cmd.enabled,
                                                previous: cmd.previous,
                                                op_seq: cmd.op_seq,
                                                error: None,
                                            },
                                        );
                                        ctx_clone.request_repaint();
                                        if cmd.enabled {
                                            tokio::spawn(async move {
                                                sync_archived_chat_list_for_session(
                                                    &s,
                                                    &gui_tx_clone,
                                                    &ctx_clone,
                                                )
                                                .await;
                                            });
                                        }
                                    }
                                    Err(err) => {
                                        crate::logger::log_error(
                                            "gui::archived_status_update",
                                            &err.to_string(),
                                        );
                                        let _ = gui_tx_clone.send(
                                            GuiEvent::ArchivedChatStatusUpdated {
                                                uin: cmd.uin,
                                                activation_gen: cmd.activation_gen,
                                                enabled: cmd.enabled,
                                                previous: cmd.previous,
                                                op_seq: cmd.op_seq,
                                                error: Some(err.to_string()),
                                            },
                                        );
                                        ctx_clone.request_repaint();
                                    }
                                }
                            }
                        },
                    ));
                }
                {
                    let session_upd = session.clone();
                    let gui_tx_upd = gui_tx.clone();
                    let ctx_upd = egui_ctx.clone();
                    tokio::spawn(crate::chat::process_fifo_channel(
                        archived_update_rx,
                        move |cmd| {
                            let session_clone = session_upd.clone();
                            let gui_tx_clone = gui_tx_upd.clone();
                            let ctx_clone = ctx_upd.clone();
                            async move {
                                let s = session_clone.lock().await.clone();
                                if !session_matches_activation(&s, &cmd.uin, cmd.activation_gen) {
                                    return;
                                }
                                let req_ver = ARCHIVED_CHAT_VERSION
                                    .load(std::sync::atomic::Ordering::SeqCst)
                                    .max(cmd.version);
                                let res = tokio::time::timeout(
                                    Duration::from_secs(20),
                                    crate::chat::update_archived_chat_list(
                                        &s,
                                        &cmd.thread_id,
                                        cmd.is_group,
                                        cmd.archive,
                                        req_ver,
                                    ),
                                )
                                .await
                                .unwrap_or_else(|_| Err(anyhow::anyhow!("hết thời gian chờ")));
                                if !session_matches_activation(&s, &cmd.uin, cmd.activation_gen) {
                                    return;
                                }
                                match res {
                                    Ok(upd) => {
                                        let ack_ver = upd.version.max(req_ver);
                                        {
                                            let Ok(mut ctrl) = ARCHIVED_RESYNC_CTRL.lock() else {
                                                return;
                                            };
                                            if !session_matches_activation(
                                                &s,
                                                &cmd.uin,
                                                cmd.activation_gen,
                                            ) {
                                                return;
                                            }
                                            if upd.need_sync {
                                                ctrl.state
                                                    .record_pending(ack_ver, cmd.activation_gen);
                                            }
                                            if ack_ver > 0 {
                                                ARCHIVED_CHAT_VERSION.fetch_max(
                                                    ack_ver,
                                                    std::sync::atomic::Ordering::SeqCst,
                                                );
                                            }
                                        }
                                        let mut synced_snapshot = None;
                                        let mut needs_retry = false;
                                        if upd.need_sync {
                                            let follow_res = tokio::time::timeout(
                                                Duration::from_secs(15),
                                                crate::chat::get_archived_chat_list(&s, 0),
                                            )
                                            .await;
                                            match follow_res {
                                                Ok(Ok(snap)) => {
                                                    let Ok(mut ctrl) = ARCHIVED_RESYNC_CTRL.lock()
                                                    else {
                                                        return;
                                                    };
                                                    if !session_matches_activation(
                                                        &s,
                                                        &cmd.uin,
                                                        cmd.activation_gen,
                                                    ) {
                                                        return;
                                                    }
                                                    if let Some(pending_ver) = ctrl
                                                        .state
                                                        .pending_version(cmd.activation_gen)
                                                    {
                                                        let min_ver = ack_ver.max(pending_ver).max(
                                                            ARCHIVED_CHAT_VERSION.load(
                                                                std::sync::atomic::Ordering::SeqCst,
                                                            ),
                                                        );
                                                        match crate::chat::evaluate_archived_resync_snapshot(
                                                            min_ver, snap,
                                                        ) {
                                                            crate::chat::ArchivedResyncEval::Apply {
                                                                items,
                                                                snapshot_version,
                                                            } => {
                                                                ARCHIVED_CHAT_VERSION.fetch_max(
                                                                    snapshot_version.max(0),
                                                                    std::sync::atomic::Ordering::SeqCst,
                                                                );
                                                                let completed = ctrl
                                                                    .complete_external_snapshot(
                                                                        cmd.activation_gen,
                                                                        snapshot_version,
                                                                    );
                                                                if !completed {
                                                                    needs_retry = true;
                                                                }
                                                                synced_snapshot = Some((
                                                                    items,
                                                                    snapshot_version,
                                                                ));
                                                            }
                                                            crate::chat::ArchivedResyncEval::StillPending => {
                                                                needs_retry = true;
                                                            }
                                                        }
                                                    }
                                                }
                                                Ok(Err(err)) => {
                                                    if !session_matches_activation(
                                                        &s,
                                                        &cmd.uin,
                                                        cmd.activation_gen,
                                                    ) {
                                                        return;
                                                    }
                                                    crate::logger::log_error(
                                                        "gui::archived_thread_resync",
                                                        &err.to_string(),
                                                    );
                                                    needs_retry = ARCHIVED_RESYNC_CTRL
                                                        .lock()
                                                        .ok()
                                                        .and_then(|ctrl| {
                                                            ctrl.state
                                                                .pending_version(cmd.activation_gen)
                                                        })
                                                        .is_some();
                                                }
                                                Err(_) => {
                                                    if !session_matches_activation(
                                                        &s,
                                                        &cmd.uin,
                                                        cmd.activation_gen,
                                                    ) {
                                                        return;
                                                    }
                                                    crate::logger::log_error(
                                                        "gui::archived_thread_resync",
                                                        "request timed out",
                                                    );
                                                    needs_retry = ARCHIVED_RESYNC_CTRL
                                                        .lock()
                                                        .ok()
                                                        .and_then(|ctrl| {
                                                            ctrl.state
                                                                .pending_version(cmd.activation_gen)
                                                        })
                                                        .is_some();
                                                }
                                            }
                                        }
                                        ARCHIVED_LIST_EPOCH
                                            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                        let _ = gui_tx_clone.send(
                                            GuiEvent::ArchivedThreadUpdated {
                                                uin: cmd.uin.clone(),
                                                activation_gen: cmd.activation_gen,
                                                thread_id: cmd.thread_id,
                                                is_group: cmd.is_group,
                                                archived: cmd.archive,
                                                previous_archived: cmd.previous_archived,
                                                op_seq: cmd.op_seq,
                                                version: ack_ver,
                                                synced_snapshot,
                                                error: None,
                                            },
                                        );
                                        ctx_clone.request_repaint();
                                        if needs_retry {
                                            schedule_archived_resync_retry(
                                                &s,
                                                &cmd.uin,
                                                cmd.activation_gen,
                                                ack_ver,
                                                &gui_tx_clone,
                                                &ctx_clone,
                                            );
                                        }
                                    }
                                    Err(err) => {
                                        crate::logger::log_error(
                                            "gui::archived_thread_update",
                                            &err.to_string(),
                                        );
                                        let _ = gui_tx_clone.send(
                                            GuiEvent::ArchivedThreadUpdated {
                                                uin: cmd.uin,
                                                activation_gen: cmd.activation_gen,
                                                thread_id: cmd.thread_id,
                                                is_group: cmd.is_group,
                                                archived: cmd.archive,
                                                previous_archived: cmd.previous_archived,
                                                op_seq: cmd.op_seq,
                                                version: req_ver,
                                                synced_snapshot: None,
                                                error: Some(err.to_string()),
                                            },
                                        );
                                        ctx_clone.request_repaint();
                                    }
                                }
                            }
                        },
                    ));
                }
                {
                    let s = session.lock().await.clone();
                    if let Some(li) = s.login.as_ref() {
                        if !li.uin.is_empty() {
                            crate::account_manager::set_active_uin(&li.uin);
                            let account = li.uin.clone();
                            let cloud_id = li.send2me_id.clone();
                            let epoch = crate::account_manager::account_epoch();
                            let gui_tx_startup = gui_tx.clone();
                            if let Ok(threads) = tokio::task::spawn_blocking(move || {
                                load_available_gui_threads(&account, &cloud_id, &gui_tx_startup)
                            })
                            .await
                            {
                                let _ = gui_tx.send(GuiEvent::StartupThreadsLoaded {
                                    account: li.uin.clone(),
                                    epoch,
                                    threads,
                                    name: li.display_name.clone(),
                                    avatar: (!li.avatar.is_empty())
                                        .then(|| li.avatar.clone()),
                                    send2me_id: li.send2me_id.clone(),
                                    is_logged_in: true,
                                    expired: s.expired_at.is_some(),
                                });
                                egui_ctx.request_repaint();
                            }
                        }
                    }
                    let _ = crate::login::get_server_info(&s).await;
                }
                // Message poll timer (HTTP `lp_chat` fallback). Match Zalo PC native behavior:
                // when the real-time `zpw_ws` WebSocket is connected & authenticated, let WS
                // carry live/offline pushes instead of hammering HTTP `lp_chat` every 1.2 s.
                let session_tick = session.clone();
                let gui_tx_tick = gui_tx.clone();
                tokio::spawn(async move {
                    let mut tick = tokio::time::interval(Duration::from_millis(1200));
                    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    let mut was_connected = false;
                    let mut connected_ticks: u32 = 0;
                    let mut roster_ticks: u32 = 0;
                    loop {
                        tick.tick().await;
                        roster_ticks = roster_ticks.wrapping_add(1);
                        let roster_due = roster_ticks >= ROSTER_SYNC_EVERY_TICKS;
                        let roster_dirty =
                            ROSTER_DIRTY.load(std::sync::atomic::Ordering::Acquire);
                        if (roster_due || roster_dirty)
                            && !crate::account_manager::active_uin().is_empty()
                            && !ROSTER_SYNC_RUNNING
                                .swap(true, std::sync::atomic::Ordering::AcqRel)
                        {
                            let s_roster = session_tick.lock().await.clone();
                            if s_roster.login.is_some() {
                                roster_ticks = 0;
                                ROSTER_DIRTY.store(false, std::sync::atomic::Ordering::Release);
                                let gui_tx_roster = gui_tx_tick.clone();
                                tokio::spawn(async move {
                                    if !resync_roster_once(s_roster, gui_tx_roster).await {
                                        ROSTER_DIRTY.store(
                                            true,
                                            std::sync::atomic::Ordering::Release,
                                        );
                                    }
                                    ROSTER_SYNC_RUNNING
                                        .store(false, std::sync::atomic::Ordering::Release);
                                });
                            } else {
                                ROSTER_SYNC_RUNNING
                                    .store(false, std::sync::atomic::Ordering::Release);
                            }
                        }
                        if crate::socket::is_connected() {
                            if !was_connected {
                                let uin = crate::account_manager::active_uin();
                                if !uin.is_empty() {
                                    flush_seen_outbox(session_tick.clone(), uin).await;
                                }
                            }
                            was_connected = true;
                            connected_ticks = connected_ticks.wrapping_add(1);
                            // While the WebSocket is up, pushes trigger an immediate
                            // coalesced poll; the timer stays only as a safety net.
                            if connected_ticks % WS_SAFETY_POLL_TICKS != 0 {
                                continue;
                            }
                        } else {
                            was_connected = false;
                            connected_ticks = 0;
                        }
                        let known_entry = KNOWN_THREADS.lock().map(|k| k.clone()).ok();
                        if let Some((account_uin, epoch, known_threads)) = known_entry {
                            if crate::account_manager::is_safe_uin(&account_uin)
                                && account_uin == crate::account_manager::active_uin()
                                && epoch == crate::account_manager::account_epoch()
                            {
                                if let Some(tx) = WORKER_TX.get() {
                                    let _ = tx.send(WorkerCmd::PollMessages {
                                        account_uin,
                                        epoch,
                                        known_threads,
                                    });
                                }
                            }
                        }
                    }
                });

                let call_bridge = std::sync::Arc::new(crate::call::CallBridge::spawn(
                    session.clone(),
                    gui_tx.clone(),
                    egui_ctx.clone(),
                ));

                // Scheduled messages worker (#38) + optional HTTP REST API server (#35)
                if let Ok(port_str) = std::env::var("CTDOZLITE_API_PORT") {
                    if let Ok(port) = port_str.parse::<u16>() {
                        if port > 0 {
                            let s_api = session.clone();
                            let cb_api = call_bridge.clone();
                            let app_locked_api = external_app_locked.clone();
                            tokio::spawn(async move {
                                let _ = crate::api_mcp::run_local_http_server_with_call_bridge(
                                    s_api,
                                    port,
                                    String::new(),
                                    Some(cb_api),
                                    Some(app_locked_api),
                                    WORKER_TX.get().cloned(),
                                )
                                .await;
                            });
                        }
                    }
                }
                {
                    let s_sched = session.clone();
                    let gui_tx_sched = gui_tx.clone();
                    let ctx_sched = egui_ctx.clone();
                    tokio::spawn(async move {
                        let mut tick = tokio::time::interval(Duration::from_secs(2));
                        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                        let mut recovered_dbs = std::collections::HashSet::<String>::new();
                        loop {
                            tick.tick().await;
                            let cur_uin = crate::account_manager::active_uin();
                            if cur_uin.is_empty() {
                                continue;
                            }
                            let db_path = crate::store::db_path_for_account(&cur_uin);
                            if recovered_dbs.insert(db_path.clone()) {
                                let scheduled =
                                    crate::scheduler::recover_stale_sending_messages(&db_path)
                                        .unwrap_or(0);
                                let (outbox, unresolved) = crate::store::MessageStore::open(&db_path)
                                    .map(|mut st| {
                                        let recovered = st.recover_pending_sends().unwrap_or(0);
                                        let unresolved = st.unresolved_pending_sends().unwrap_or_default();
                                        (recovered, unresolved)
                                    })
                                    .unwrap_or((0, Vec::new()));
                                if scheduled > 0 || outbox > 0 {
                                    let _ = gui_tx_sched.send(GuiEvent::ScheduledListUpdated);
                                    ctx_sched.request_repaint();
                                }
                                let surface_count = unresolved
                                    .iter()
                                    .filter(|row| {
                                        row.kind == crate::store::PendingSendKind::Text
                                            && !is_edit_pending_outbox_text(&row.text)
                                    })
                                    .count();
                                if surface_count > 0 {
                                    // Goes over the worker bridge too, so a GUI attached
                                    // by IPC sees it, not only the daemon's local state.
                                    let _ = gui_tx_sched.send(GuiEvent::StatusUpdate(format!(
                                        "Có {} tin nhắn chưa gửi được; mở hội thoại để xem và thử lại.",
                                        surface_count
                                    )));
                                    for row in &unresolved {
                                        if row.kind != crate::store::PendingSendKind::Text
                                            || is_edit_pending_outbox_text(&row.text)
                                        {
                                            continue;
                                        }
                                        let _ = gui_tx_sched.send(GuiEvent::SendFailed {
                                            thread_id: row.thread_id.clone(),
                                            text: row.text.clone(),
                                            error: if row.error.is_empty() {
                                                "Lần gửi trước chưa hoàn tất".to_string()
                                            } else {
                                                row.error.clone()
                                            },
                                            client_message_id: (!row.cli_msg_id.is_empty())
                                                .then(|| row.cli_msg_id.clone()),
                                        });
                                    }
                                    ctx_sched.request_repaint();
                                }
                            }
                            let now_ts = crate::login::unix_now() as i64;
                            let due = crate::scheduler::claim_due_scheduled_messages(
                                &db_path,
                                now_ts,
                            )
                            .unwrap_or_default();
                            if due.is_empty() {
                                continue;
                            }
                            let s = s_sched.lock().await.clone();
                            if s.login.is_none() || !session_matches_active(&s) {
                                for item in due {
                                    let _ = crate::scheduler::mark_scheduled_failed(
                                        &db_path,
                                        item.id,
                                        "Chưa đăng nhập phiên Zalo",
                                    );
                                }
                                let _ = gui_tx_sched.send(GuiEvent::ScheduledListUpdated);
                                ctx_sched.request_repaint();
                                continue;
                            }
                            for item in due {
                                let client_id = crate::chat::next_client_message_id();
                                let send_res = if item.is_group {
                                    crate::chat::send_group_message_with_client_id(&s, &item.thread_id, &item.text, client_id)
                                        .await
                                } else {
                                    crate::chat::send_message_with_client_id(&s, &item.thread_id, &item.text, client_id).await
                                };
                                match send_res {
                                    Ok(resp) => {
                                        if let Some(code) = resp_error_code(&resp) {
                                            let _ = crate::scheduler::mark_scheduled_failed(
                                                &db_path,
                                                item.id,
                                                &format!("Mã lỗi Zalo {code}"),
                                            );
                                        } else {
                                            let msg_id = extract_msg_id(&resp);
                                            let _ = crate::scheduler::mark_scheduled_sent(
                                                &db_path,
                                                item.id,
                                            );
                                            let _ = gui_tx_sched.send(GuiEvent::MessageSent {
                                                client_message_id: client_id.to_string(),
                                                thread_id: item.thread_id.clone(),
                                                text: item.text.clone(),
                                                msg_id,
                                            });
                                        }
                                    }
                                    Err(e) => {
                                        let _ = crate::scheduler::mark_scheduled_failed(
                                            &db_path,
                                            item.id,
                                            &e.to_string(),
                                        );
                                    }
                                }
                            }
                            let _ = gui_tx_sched.send(GuiEvent::ScheduledListUpdated);
                            ctx_sched.request_repaint();
                        }
                    });
                }
                {
                    // Vanish sweep (tin nhắn tự xoá local-only): nhịp tick 2s riêng.
                    // RẺ: early-return ngay khi `VANISH_THREADS` rỗng (cache memory, không
                    // query DB mỗi tick). Chỉ thread có vanish mới đọc SQLite + gửi event.
                    let gui_tx_vanish = gui_tx.clone();
                    let ctx_vanish = egui_ctx.clone();
                    tokio::spawn(async move {
                        let mut tick = tokio::time::interval(Duration::from_secs(2));
                        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                        let mut db_compact_ticks: u32 = 0;
                        loop {
                            tick.tick().await;
                            let cur_uin = crate::account_manager::active_uin();
                            let cur_epoch = crate::account_manager::account_epoch();
                            if cur_uin.is_empty() {
                                continue;
                            }
                            db_compact_ticks = db_compact_ticks.wrapping_add(1);
                            if db_compact_ticks % 900 == 0 {
                                let compact_db = crate::store::db_path_for_account(&cur_uin);
                                let _ = tokio::task::spawn_blocking(move || {
                                    crate::chat::with_account_storage_lock(|| {
                                        if let Ok(store) =
                                            crate::store::MessageStore::open(&compact_db)
                                        {
                                            let _ = store.maintenance_compact();
                                        }
                                    });
                                })
                                .await;
                            }
                            let watch: Vec<String> = VANISH_THREADS
                                .lock()
                                .ok()
                                .filter(|v| v.0 == cur_uin && v.1 == cur_epoch)
                                .map(|v| v.2.clone())
                                .unwrap_or_default();
                            if watch.is_empty() {
                                continue;
                            }
                            let db_path = crate::store::db_path_for_account(&cur_uin);
                            let sweep_uin = cur_uin.clone();
                            let now_ms = crate::login::unix_now().saturating_mul(1000);
                            let swept: Vec<(String, Vec<String>)> =
                                tokio::task::spawn_blocking(move || {
                                    crate::chat::with_account_storage_lock(|| {
                                        let mut out = Vec::new();
                                        let Ok(mut store) =
                                            crate::store::MessageStore::open(&db_path)
                                        else {
                                            return out;
                                        };
                                        if store.ensure_storage_owner(&sweep_uin).is_err() {
                                            return out;
                                        }
                                        for tid in watch {
                                            let Ok(msgs) = store.messages_for(&tid, 500) else {
                                                continue;
                                            };
                                            if msgs.is_empty() {
                                                continue;
                                            }
                                            let Some((dur, start)) =
                                                store.load_thread_vanish(&tid)
                                            else {
                                                continue;
                                            };
                                            let setting = crate::chat::VanishSetting {
                                                duration_sec: dur,
                                                started_at_sec: start,
                                            };
                                            let dur_ms = dur.saturating_mul(1000);
                                            let start_ms = start.saturating_mul(1000);
                                            let mut expired_ids = Vec::new();
                                            for sm in msgs {
                                                if sm.text.trim()
                                                    == crate::chat::VANISH_EXPIRED_TEXT
                                                    || sm.raw_json.trim()
                                                        == crate::store::VANISH_TOMBSTONE_JSON
                                                {
                                                    continue;
                                                }
                                                let ts =
                                                    crate::clock::normalize_ts_ms(sm.ts);
                                                if ts < start_ms {
                                                    continue;
                                                }
                                                if now_ms.saturating_sub(ts) >= dur_ms
                                                    && setting.is_expired(ts, now_ms)
                                                {
                                                    expired_ids.push(sm.msg_id.clone());
                                                }
                                            }
                                            if !expired_ids.is_empty() {
                                                let mut flipped_ids = Vec::new();
                                                for msg_id in &expired_ids {
                                                    if matches!(
                                                        store.mark_message_vanished(&tid, msg_id),
                                                        Ok(true)
                                                    ) {
                                                        flipped_ids.push(msg_id.clone());
                                                    }
                                                }
                                                if !flipped_ids.is_empty() {
                                                    out.push((tid, flipped_ids));
                                                }
                                            }
                                        }
                                        out
                                    })
                                })
                                .await
                                .unwrap_or_default();
                            if swept.is_empty()
                                || crate::account_manager::active_uin() != cur_uin
                                || crate::account_manager::account_epoch() != cur_epoch
                            {
                                continue;
                            }
                            for (tid, ids) in swept {
                                let _ = gui_tx_vanish.send(GuiEvent::VanishExpired {
                                    thread_id: tid,
                                    expired_ids: ids,
                                });
                            }
                            ctx_vanish.request_repaint();
                        }
                    });
                }
                {
                    // Reminder tick (WaveA1): ké nhịp 2s của vanish sweep — claim
                    // message_reminders tới hạn qua mọi DB acc rồi bắn ReminderDue 1 lần.
                    // Không early-return theo VANISH_THREADS (reminder độc lập vanish).
                    let gui_tx_rem = gui_tx.clone();
                    let ctx_rem = egui_ctx.clone();
                    tokio::spawn(async move {
                        let mut tick = tokio::time::interval(Duration::from_secs(2));
                        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                        loop {
                            tick.tick().await;
                            let cur_uin = crate::account_manager::active_uin();
                            if cur_uin.is_empty() {
                                continue;
                            }
                            let cur_epoch = crate::account_manager::account_epoch();
                            let claim_scope =
                                crate::scheduler::ScheduledDispatchScope::capture_for_account(
                                    &cur_uin,
                                );
                            let now_sec = crate::login::unix_now() as i64;
                            let due: Vec<crate::store::ReminderItem> =
                                tokio::task::spawn_blocking(move || {
                                    let mut out = Vec::new();
                                    if crate::account_manager::active_uin() != cur_uin
                                        || crate::account_manager::account_epoch() != cur_epoch
                                    {
                                        return out;
                                    }
                                    let db = crate::store::db_path_for_account(&cur_uin);
                                    crate::chat::with_account_storage_lock(|| {
                                        if let Ok(mut store) =
                                            crate::store::MessageStore::open(&db)
                                        {
                                            if store.ensure_storage_owner(&cur_uin).is_ok() {
                                                out.extend(store.claim_due_reminders(now_sec));
                                            }
                                        }
                                    });
                                    out.sort_by_key(|r| r.due_at);
                                    out
                                })
                                .await
                                .unwrap_or_default();
                            if due.is_empty() || !claim_scope.is_current() {
                                continue;
                            }
                            let _ = gui_tx_rem.send(GuiEvent::ReminderDue(due));
                            ctx_rem.request_repaint();
                        }
                    });
                }
                {
                    // Script per-thread trigger on_interval: nhịp 60s, chỉ DB acc đang dùng.
                    // RẺ: mở DB 1 lần/tick, chỉ chạy script tới hạn; outbox drain qua SendMessage.
                    let gui_tx_script = gui_tx.clone();
                    let ctx_script = egui_ctx.clone();
                    tokio::spawn(async move {
                        let mut tick = tokio::time::interval(Duration::from_secs(60));
                        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                        loop {
                            tick.tick().await;
                            let login_uin = crate::account_manager::active_uin();
                            if login_uin.is_empty() {
                                continue;
                            }
                            let now_sec = crate::login::unix_now();
                            let due: Vec<(
                                String,
                                String,
                                Vec<crate::chat::Thread>,
                                Vec<crate::thread_script::ThreadScript>,
                            )> = tokio::task::spawn_blocking({
                                let login_uin = login_uin.clone();
                                move || {
                                    let mut out = Vec::new();
                                    // DB của acc đang dùng (per-acc path).
                                    let db = crate::store::db_path_for_account(&login_uin);
                                    {
                                        let store = match crate::store::MessageStore::open(&db) {
                                            Ok(s) => s,
                                            Err(_) => return out,
                                        };
                                        let enabled = store.all_enabled_scripts();
                                        if enabled.is_empty() {
                                            return out;
                                        }
                                        let threads =
                                            load_hydrated_threads_for_account(&login_uin, 20);
                                        // Gom theo thread: chỉ script interval + tới hạn.
                                        let mut by_thread: std::collections::HashMap<
                                            String,
                                            Vec<crate::thread_script::ThreadScript>,
                                        > = std::collections::HashMap::new();
                                        for s in enabled {
                                            if let crate::thread_script::TriggerKind::OnInterval(
                                                every,
                                            ) = crate::thread_script::parse_trigger(
                                                &s.trigger,
                                                &s.trigger_arg,
                                            ) {
                                                let last: i64 = store
                                                    .thread_kv_get(
                                                        &s.thread_id,
                                                        &crate::thread_script::last_run_key(s.id),
                                                    )
                                                    .and_then(|v| v.parse().ok())
                                                    .unwrap_or(0);
                                                if crate::thread_script::interval_due(
                                                    last, every, now_sec,
                                                ) {
                                                    by_thread
                                                        .entry(s.thread_id.clone())
                                                        .or_default()
                                                        .push(s);
                                                }
                                            }
                                        }
                                        for (tid, scripts) in by_thread {
                                            out.push((db.clone(), tid, threads.clone(), scripts));
                                        }
                                    }
                                    out
                                }
                            })
                            .await
                            .unwrap_or_default();
                            for (db, tid, snapshot, scripts) in due {
                                let ev = crate::thread_script::ScriptEvent::interval();
                                for s in &scripts {
                                    match crate::thread_script::run_script(
                                        &db, &snapshot, &tid, s, &ev,
                                    ) {
                                        Ok(res) => {
                                            for o in res.outbox {
                                                if let Some(wtx) = WORKER_TX.get() {
                                                    let is_group = snapshot
                                                        .iter()
                                                        .find(|t| t.id == o.thread_id)
                                                        .map(|t| t.is_group)
                                                        .unwrap_or(false);
                                                    // Drain outbox qua SendMessage có sẵn.
                                                    let _ = wtx.send(WorkerCmd::SendMessage {
                                                        client_message_id: String::new(),
                                                        to_id: o.thread_id.clone(),
                                                        text: o.text.clone(),
                                                        is_group,
                                                    });
                                                }
                                            }
                                            for t in res.toasts {
                                                let _ = gui_tx_script.send(
                                                    GuiEvent::ScriptToast {
                                                        thread_id: tid.clone(),
                                                        message: t,
                                                    },
                                                );
                                            }
                                            let _ = gui_tx_script.send(
                                                GuiEvent::ScriptLogsUpdated { thread_id: tid.clone() },
                                            );
                                            ctx_script.request_repaint();
                                        }
                                        Err(e) => {
                                            crate::thread_script::persist_error_log(
                                                &db,
                                                &tid,
                                                &s.name,
                                                &e.to_string(),
                                            );
                                            let _ = gui_tx_script.send(
                                                GuiEvent::ScriptLogsUpdated { thread_id: tid.clone() },
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    });
                }
                {
                    let s_kw = session.clone();
                    let gui_tx_kw = gui_tx.clone();
                    let ctx_kw = egui_ctx.clone();
                    tokio::spawn(async move {
                        let s = s_kw.lock().await.clone();
                        if s.login.is_some() {
                            if let Some(tx) = WORKER_TX.get() {
                                let _ = tx.send(WorkerCmd::RefreshThreads);
                            }
                            if let Ok(kws) = crate::chat::fetch_sticker_suggest_keywords(&s).await {
                                if !kws.is_empty() {
                                    let _ = gui_tx_kw
                                        .send(GuiEvent::StickerSuggestKeywordsLoaded(kws));
                                    ctx_kw.request_repaint();
                                }
                            }
                        }
                    });
                }

                // 1) Real-time `zpw_ws` WebSocket loop for instant chat messages + VoIP events
                {
                    let s_ws = session.clone();
                    let cb = call_bridge.clone();
                    let gui_tx_ws = gui_tx.clone();
                    let ctx_ws = egui_ctx.clone();
                    tokio::spawn(async move {
                        let mut ws_rx: Option<
                            tokio::sync::mpsc::UnboundedReceiver<crate::socket::WsEvent>,
                        > = None;
                        let mut ws_sek = String::new();
                        let mut ws_uin = String::new();
                        loop {
                            let s_snap = s_ws.lock().await.clone();
                            if s_snap.login.is_some() {
                                let cur_sek = s_snap.zpw_sek.clone().unwrap_or_default();
                                let cur_uin = s_snap
                                    .login
                                    .as_ref()
                                    .map(|l| l.uin.as_str())
                                    .unwrap_or_default()
                                    .to_string();
                                if !cur_sek.is_empty()
                                    && (ws_rx.is_none() || ws_sek != cur_sek || ws_uin != cur_uin)
                                {
                                    ws_sek = cur_sek;
                                    ws_uin = cur_uin;
                                    ws_rx = Some(crate::socket::spawn(s_snap.clone()));
                                }
                                if let Some(rx) = ws_rx.as_mut() {
                                    let ws_gen = crate::account_manager::account_epoch();
                                    match tokio::time::timeout(
                                        Duration::from_millis(1500),
                                        rx.recv(),
                                    )
                                    .await
                                    {
                                        Ok(Some(ev)) => {
                                            if !session_matches_activation(&s_snap, &ws_uin, ws_gen) {
                                                continue;
                                            }
                                            crate::reactions::trace_ws_payload(
                                                ev.cmd,
                                                ev.sub_cmd,
                                                &ev.payload,
                                            );
                                            let data_node = ev
                                                .payload
                                                .get("data")
                                                .unwrap_or(&ev.payload);
                                            let voip_now_ms =
                                                crate::login::unix_now() * 1000;
                                            for voip_ev in
                                                crate::call::extract_voip_controls(data_node)
                                            {
                                                match crate::call::classify_ws_voip_control(
                                                    &voip_ev,
                                                    voip_now_ms,
                                                ) {
                                                    crate::call::WsVoipFreshness::Fresh => {
                                                        cb.handle_control_event(voip_ev);
                                                    }
                                                    crate::call::WsVoipFreshness::MissingTs => {
                                                        crate::call::trace_line(
                                                            "WS_INVITE",
                                                            format!(
                                                                "passing ts-less invite act={}",
                                                                voip_ev
                                                                    .get("act")
                                                                    .and_then(|v| v.as_str())
                                                                    .unwrap_or("")
                                                            ),
                                                        );
                                                        cb.handle_control_event(voip_ev);
                                                    }
                                                    crate::call::WsVoipFreshness::Stale => {}
                                                }
                                            }
                                            crate::chat::dispatch_file_done_controls(data_node);
                                            let mute_evs = crate::chat::extract_mute_controls(
                                                data_node,
                                                crate::login::unix_now() as i64,
                                            );
                                            if !mute_evs.is_empty()
                                                && session_matches_activation(
                                                    &s_snap, &ws_uin, ws_gen,
                                                )
                                            {
                                                bump_mute_sync_epoch();
                                                let _ = gui_tx_ws.send(
                                                    GuiEvent::MuteEventsReceived {
                                                        account: ws_uin.clone(),
                                                        epoch: ws_gen,
                                                        events: mute_evs,
                                                    },
                                                );
                                                ctx_ws.request_repaint();
                                            }
                                            let (typing_evs, seen_evs) =
                                                crate::chat::extract_typing_and_seen_controls(data_node);
                                            if !typing_evs.is_empty() {
                                                let _ = gui_tx_ws.send(GuiEvent::TypingEventsReceived(typing_evs));
                                                ctx_ws.request_repaint();
                                            }
                                            if !seen_evs.is_empty() {
                                                let _ = gui_tx_ws.send(GuiEvent::SeenEventsReceived(seen_evs));
                                                ctx_ws.request_repaint();
                                            }
                                            let react_evs =
                                                crate::reactions::parse_reaction_events(data_node);
                                            if !react_evs.is_empty() {
                                                let _ = gui_tx_ws
                                                    .send(GuiEvent::ReactionEventsReceived(react_evs));
                                                ctx_ws.request_repaint();
                                            }
                                            let archived_evs =
                                                crate::chat::extract_archived_chat_controls(data_node);
                                            let archived_status_evs =
                                                crate::chat::extract_archived_chat_status_controls(
                                                    data_node,
                                                );
                                            if !archived_evs.is_empty()
                                                || !archived_status_evs.is_empty()
                                            {
                                                dispatch_archived_control_events(
                                                    archived_evs,
                                                    archived_status_evs,
                                                    &s_snap,
                                                    ws_gen,
                                                    &gui_tx_ws,
                                                    &ctx_ws,
                                                );
                                            }

                                            let sync_evs =
                                                crate::chat::extract_sync_control_events_v2(data_node);
                                            if !sync_evs.is_empty() {
                                                let s_sync = s_snap.clone();
                                                let gui_tx_sync = gui_tx_ws.clone();
                                                let ctx_sync = ctx_ws.clone();
                                                tokio::spawn(async move {
                                                    handle_mobile_sync_controls(
                                                        sync_evs,
                                                        s_sync,
                                                        gui_tx_sync,
                                                        ctx_sync,
                                                        true,
                                                    )
                                                    .await;
                                                });
                                            }
                                            if ev.is_chat_ish() {
                                                // A chat push is the interrupt: fetch the full
                                                // messages now (coalesced) instead of waiting
                                                // for the next timer tick.
                                                request_message_poll();
                                                let mut ws_threads = Vec::new();
                                                let mut ws_seen: std::collections::HashSet<String> =
                                                    std::collections::HashSet::new();
                                                if let Some(li) = s_snap.login.as_ref() {
                                                    if !li.send2me_id.is_empty() {
                                                        ws_seen.insert(li.send2me_id.clone());
                                                        ws_threads.push(Thread {
                                                            presentation: Default::default(),
                                                            unread: Default::default(),
                                                            id: li.send2me_id.clone(),
                                                            name: "Cloud của tôi (Lưu trữ)"
                                                                .into(),
                                                            preview: String::new(),
                                                            time: String::new(),
                                                            avatar: None,
                                                            is_group: false,
                                                            messages: Vec::new(),
                                                            vanish: None,
                                                        });
                                                    }
                                                }
                                                if let Ok(known) = KNOWN_THREADS.lock() {
                                                    if known.0 == ws_uin && known.1 == ws_gen {
                                                        for (id, name, is_group) in known.2.iter() {
                                                            if ws_seen.insert(id.clone()) {
                                                                ws_threads.push(Thread {
                                                                    presentation: Default::default(),
                                                                    unread: Default::default(),
                                                                    id: id.clone(),
                                                                    name: name.clone(),
                                                                    preview: String::new(),
                                                                    time: String::new(),
                                                                    avatar: None,
                                                                    is_group: *is_group,
                                                                    messages: Vec::new(),
                                                                    vanish: None,
                                                                });
                                                            }
                                                        }
                                                    }
                                                }
                                                crate::chat::merge_previews_for_account(
                                                    &mut ws_threads,
                                                    &ev.payload,
                                                    Some(&ws_uin),
                                                );
                                                ws_threads.retain(|t| !t.messages.is_empty());
                                                if !ws_threads.is_empty()
                                                    && session_matches_activation(
                                                        &s_snap, &ws_uin, ws_gen,
                                                    )
                                                {
                                                    let _ = gui_tx_ws.send(
                                                        GuiEvent::LiveThreadsUpdated {
                                                            account: ws_uin.clone(),
                                                            epoch: ws_gen,
                                                            threads: ws_threads.clone(),
                                                        },
                                                    );
                                                    ctx_ws.request_repaint();
                                                    let needs_resolve = ws_threads.iter().any(|t| {
                                                        !t.presentation.contact_name
                                                            && (t.name.is_empty()
                                                                || crate::chat::is_placeholder_thread_name(&t.name, &t.id)
                                                                || crate::chat::is_generic_thread_name(&t.name))
                                                    });
                                                    if needs_resolve {
                                                        let s_bg = s_snap.clone();
                                                        let uin_bg = ws_uin.clone();
                                                        let gui_tx_bg = gui_tx_ws.clone();
                                                        let ctx_bg = ctx_ws.clone();
                                                        tokio::spawn(async move {
                                                            let mut resolved = ws_threads;
                                                            crate::chat::resolve_thread_names(
                                                                &s_bg,
                                                                &mut resolved,
                                                            )
                                                            .await;
                                                            if session_matches_activation(
                                                                &s_bg, &uin_bg, ws_gen,
                                                            ) {
                                                                let _ = gui_tx_bg.send(
                                                                    GuiEvent::ThreadsUpdated {
                                                                        account: uin_bg,
                                                                        epoch: ws_gen,
                                                                        threads: resolved,
                                                                    },
                                                                );
                                                                ctx_bg.request_repaint();
                                                            }
                                                        });
                                                    }
                                                }
                                            }
                                        }
                                        Ok(None) => {
                                            ws_rx = None;
                                            tokio::time::sleep(Duration::from_secs(2)).await;
                                        }
                                        Err(_) => {}
                                    }
                                } else {
                                    tokio::time::sleep(Duration::from_secs(2)).await;
                                }
                            } else {
                                ws_rx = None;
                                ws_sek.clear();
                                ws_uin.clear();
                                tokio::time::sleep(Duration::from_secs(3)).await;
                            }
                        }
                    });
                }

                // 2) Background HTTP long-poll fallback for VoIP & mute control events (`lp_control`)
                {
                    let s_ctrl = session.clone();
                    let cps = ctrl_poll_state.clone();
                    let cb = call_bridge.clone();
                    let gui_tx_ctrl = gui_tx.clone();
                    let ctx_ctrl = egui_ctx.clone();
                    tokio::spawn(async move {
                        let mut last_ctrl_uin = String::new();
                        let mut last_ctrl_epoch = current_poll_reset_epoch();
                        loop {
                            let cur_epoch = current_poll_reset_epoch();
                            if cur_epoch != last_ctrl_epoch {
                                last_ctrl_epoch = cur_epoch;
                                last_ctrl_uin.clear();
                            }
                            let s_snap = s_ctrl.lock().await.clone();
                            if s_snap.login.is_some() {
                                let cur_uin = s_snap
                                    .login
                                    .as_ref()
                                    .map(|l| l.uin.as_str())
                                    .unwrap_or_default()
                                    .to_string();
                                if cur_uin != last_ctrl_uin {
                                    last_ctrl_uin = cur_uin.clone();
                                    *cps.lock().await = crate::call::CtrlPollState::default();
                                }
                                let poll_gen = crate::account_manager::account_epoch();
                                let ctrl_res = {
                                    let mut st = cps.lock().await;
                                    crate::call::poll_control_events_full(&s_snap, &mut st).await
                                };
                                if let Ok(batch) = ctrl_res {
                                    for ev in batch.voip {
                                        cb.handle_control_event(ev);
                                    }
                                    if !batch.mute.is_empty()
                                        && session_matches_activation(&s_snap, &cur_uin, poll_gen)
                                    {
                                        bump_mute_sync_epoch();
                                        let _ = gui_tx_ctrl.send(GuiEvent::MuteEventsReceived {
                                            account: cur_uin.clone(),
                                            epoch: poll_gen,
                                            events: batch.mute,
                                        });
                                        ctx_ctrl.request_repaint();
                                    }
                                    if batch.mute_needs_resync
                                        && session_matches_activation(&s_snap, &cur_uin, poll_gen)
                                    {
                                        let s_mute = s_snap.clone();
                                        let uin_mute = cur_uin.clone();
                                        let gui_tx_mute = gui_tx_ctrl.clone();
                                        let ctx_mute = ctx_ctrl.clone();
                                        tokio::spawn(async move {
                                            resync_mute_snapshot_with_retry(
                                                &s_mute,
                                                &uin_mute,
                                                poll_gen,
                                                &gui_tx_mute,
                                                &ctx_mute,
                                            )
                                            .await;
                                        });
                                    }
                                    if !batch.typing.is_empty() && session_matches_active(&s_snap) {
                                        let _ = gui_tx_ctrl
                                            .send(GuiEvent::TypingEventsReceived(batch.typing));
                                        ctx_ctrl.request_repaint();
                                    }
                                    if !batch.seen.is_empty() && session_matches_active(&s_snap) {
                                        let _ = gui_tx_ctrl
                                            .send(GuiEvent::SeenEventsReceived(batch.seen));
                                        ctx_ctrl.request_repaint();
                                    }
                                    if !batch.archived_chat.is_empty()
                                        || !batch.archived_chat_status.is_empty()
                                    {
                                        dispatch_archived_control_events(
                                            batch.archived_chat,
                                            batch.archived_chat_status,
                                            &s_snap,
                                            poll_gen,
                                            &gui_tx_ctrl,
                                            &ctx_ctrl,
                                        );
                                    }
                                    if batch.archived_status_needs_resync
                                        && session_matches_activation(&s_snap, &cur_uin, poll_gen)
                                    {
                                        let s_status = s_snap.clone();
                                        let gui_tx_status = gui_tx_ctrl.clone();
                                        let ctx_status = ctx_ctrl.clone();
                                        tokio::spawn(async move {
                                            sync_archived_chat_status_for_session(
                                                &s_status,
                                                &gui_tx_status,
                                                &ctx_status,
                                            )
                                            .await;
                                        });
                                    }
                                    if !batch.sync.is_empty() && session_matches_active(&s_snap) {
                                        let s_sync = s_snap.clone();
                                        let gui_tx_sync = gui_tx_ctrl.clone();
                                        let ctx_sync = ctx_ctrl.clone();
                                        let sync_evs = batch.sync;
                                        tokio::spawn(async move {
                                            handle_mobile_sync_controls(
                                                sync_evs,
                                                s_sync,
                                                gui_tx_sync,
                                                ctx_sync,
                                                false,
                                            )
                                            .await;
                                        });
                                    }
                                } else {
                                    tokio::time::sleep(Duration::from_secs(5)).await;
                                }
                            } else {
                                last_ctrl_uin.clear();
                                *cps.lock().await = crate::call::CtrlPollState::default();
                                tokio::time::sleep(Duration::from_secs(3)).await;
                            }
                        }
                    });
                }

                // 3) Periodic GitHub Releases API update checker (polls every 30 minutes)
                {
                    let gui_tx_upd = gui_tx.clone();
                    let ctx_upd = egui_ctx.clone();
                    tokio::spawn(async move {
                        let mut ticker = tokio::time::interval(Duration::from_secs(30 * 60));
                        // First tick fires immediately; skip it because ZaloGuiApp::new already
                        // dispatches an initial CheckForUpdates on startup.
                        ticker.tick().await;
                        loop {
                            ticker.tick().await;
                            let res = fetch_github_latest_release(receive_beta_updates()).await;
                            let _ = gui_tx_upd.send(GuiEvent::UpdateCheckFinished {
                                result: res,
                                silent: true,
                            });
                            ctx_upd.request_repaint();
                        }
                    });
                }

                // Inactive accounts keep a passive socket so they still notify (multi-account).
                {
                    let gui_tx_bg = gui_tx.clone();
                    let ctx_bg = egui_ctx.clone();
                    let sink: crate::background_accounts::ActivitySink =
                        std::sync::Arc::new(move |activity| {
                            // A closed UI channel means the app is shutting down.
                            let _ = gui_tx_bg.send(GuiEvent::BackgroundAccountActivity(activity));
                            ctx_bg.request_repaint();
                        });
                    tokio::spawn(crate::background_accounts::supervise(session.clone(), sink));
                }

                {
                    let gui_tx_lock = gui_tx.clone();
                    let ctx_lock = egui_ctx.clone();
                    tokio::spawn(async move {
                        let mut tick = tokio::time::interval(Duration::from_secs(5));
                        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                        tick.tick().await;
                        let mut last_wall = crate::login::unix_now();
                        loop {
                            tick.tick().await;
                            let now_wall = crate::login::unix_now();
                            if let Some(jump_secs) =
                                crate::app_lock::classify_sleep_jump(last_wall, now_wall, true)
                            {
                                let _ = gui_tx_lock.send(GuiEvent::SystemWakeDetected { jump_secs });
                                ctx_lock.request_repaint();
                            } else if IDLE_LOCK_TIMEOUT_SECS
                                .load(std::sync::atomic::Ordering::Relaxed)
                                > 0
                            {
                                let _ = gui_tx_lock.send(GuiEvent::LockWatchdogTick);
                                ctx_lock.request_repaint();
                            }
                            last_wall = now_wall;
                        }
                    });
                }

                let mut current_qr_task: Option<tokio::task::JoinHandle<()>> = None;
                let mut current_password_task: Option<tokio::task::JoinHandle<()>> = None;
                let mut backup_operation: Option<std::sync::Arc<BackupOperation>> = None;

                let media_decode_sem = std::sync::Arc::new(tokio::sync::Semaphore::new(
                    crate::media_resources::ACTIVE_JOBS,
                ));
                let media_fetch_sem = std::sync::Arc::new(tokio::sync::Semaphore::new(16));
                let video_thumb_sem = std::sync::Arc::new(tokio::sync::Semaphore::new(2));
                let doc_preview_bytes: std::sync::Arc<DocPreviewByteCache> =
                    std::sync::Arc::new(std::sync::Mutex::new(
                        crate::mem_compact::BoundedCache::new(
                            DOC_PREVIEW_CACHE_ENTRIES,
                            DOC_PREVIEW_CACHE_MAX_BYTES,
                        ),
                    ));
                #[derive(Clone, Copy)]
                struct HistoryLoadRequest {
                    is_group: bool,
                    have: usize,
                    user_initiated: bool,
                }
                struct HistoryLoadInflightEntry {
                    owner_id: u64,
                    followup_explicit: Option<HistoryLoadRequest>,
                    followup_refresh: Option<HistoryLoadRequest>,
                }
                let history_load_seq =
                    std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1));
                let history_wipe_gen =
                    std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
                let history_wipe_gate = std::sync::Arc::new(std::sync::Mutex::new(()));
                // Tier 4 locks for LoadGroupHistory coalescing, DB window, cloud resume, and pending writes.
                let history_load_inflight = std::sync::Arc::new(std::sync::Mutex::new(
                    std::collections::HashMap::<(u64, u64, String), HistoryLoadInflightEntry>::new(),
                ));
                let history_db_min_window = std::sync::Arc::new(std::sync::Mutex::new(
                    std::collections::HashMap::<(u64, u64, String), usize>::new(),
                ));
                let history_cloud_resume = std::sync::Arc::new(std::sync::Mutex::new(
                    std::collections::HashMap::<(u64, u64, String), (String, bool)>::new(),
                ));
                let history_pending_persist = std::sync::Arc::new(std::sync::Mutex::new(
                    std::collections::HashMap::<(u64, u64, String), Thread>::new(),
                ));
                let backup_image_sem = std::sync::Arc::new(tokio::sync::Semaphore::new(2));
                let (persist_tx, persist_rx) = std::sync::mpsc::channel::<(
                    String,
                    u64,
                    crate::scheduler::ScheduledDispatchScope,
                    Vec<Thread>,
                )>();
                let _ = std::thread::Builder::new()
                    .name("persist-threads".into())
                    .spawn(move || {
                        let persist_scoped = |
                            uin: &str,
                            epoch: u64,
                            scope: &crate::scheduler::ScheduledDispatchScope,
                            snapshot: &[Thread],
                        | {
                            if !crate::account_manager::is_safe_uin(uin)
                                || uin != crate::account_manager::active_uin()
                                || epoch != crate::account_manager::account_epoch()
                            {
                                return;
                            }
                            let _ = crate::thread_script::with_current_data_scope(scope, || {
                                crate::chat::persist_account_threads_and_summary(
                                    uin, snapshot, true,
                                )
                            });
                        };
                        while let Ok((mut uin, mut epoch, mut scope, mut snapshot)) =
                            persist_rx.recv()
                        {
                            while let Ok((next_uin, next_epoch, next_scope, next_snapshot)) =
                                persist_rx.try_recv()
                            {
                                if next_uin == uin && next_epoch == epoch {
                                    scope = next_scope;
                                    snapshot = next_snapshot;
                                } else {
                                    persist_scoped(&uin, epoch, &scope, &snapshot);
                                    uin = next_uin;
                                    epoch = next_epoch;
                                    scope = next_scope;
                                    snapshot = next_snapshot;
                                }
                            }
                            persist_scoped(&uin, epoch, &scope, &snapshot);
                        }
                    });
                let (draft_tx, draft_rx) = std::sync::mpsc::channel::<DraftWrite>();
                let _ = std::thread::Builder::new()
                    .name("draft-writer".into())
                    .spawn(move || {
                        while let Ok(item) = draft_rx.recv() {
                            match item {
                                DraftWrite::Flush(ack) => ack.signal(),
                                DraftWrite::Draft {
                                    uin,
                                    thread_id,
                                    text,
                                    reply_ref,
                                } => {
                                    if !crate::account_manager::is_safe_uin(&uin) {
                                        continue;
                                    }
                                    let db = crate::store::db_path_for_account(&uin);
                                    if let Ok(mut store) =
                                        crate::store::MessageStore::open(&db)
                                    {
                                        if let Err(err) = store.set_draft(
                                            &thread_id,
                                            &text,
                                            &reply_ref,
                                            crate::login::unix_now(),
                                        ) {
                                            crate::logger::log_error(
                                                "gui::worker::SaveDraft",
                                                &err.to_string(),
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    });
                let (star_tx, star_rx) = std::sync::mpsc::channel::<StarWrite>();
                let star_gui_tx = gui_tx.clone();
                let star_ctx = egui_ctx.clone();
                let _ = std::thread::Builder::new()
                    .name("star-writer".into())
                    .spawn(move || {
                        while let Ok(item) = star_rx.recv() {
                            let StarWrite {
                                uin,
                                epoch,
                                thread_id,
                                msg_id,
                                starred,
                            } = item;
                            let error = if crate::account_manager::is_safe_uin(&uin) {
                                let db = crate::store::db_path_for_account(&uin);
                                match crate::store::MessageStore::open(&db) {
                                    Ok(mut store) => store
                                        .set_message_starred(
                                            &msg_id,
                                            &thread_id,
                                            starred,
                                            crate::login::unix_now() as i64,
                                        )
                                        .err()
                                        .map(|e| e.to_string()),
                                    Err(e) => Some(e.to_string()),
                                }
                            } else {
                                Some("Tài khoản không hợp lệ".to_string())
                            };
                            let _ = star_gui_tx.send(GuiEvent::MessageStarred {
                                uin,
                                epoch,
                                thread_id,
                                msg_id,
                                starred,
                                error,
                            });
                            star_ctx.request_repaint();
                        }
                    });
                while let Some(cmd) = cmd_rx.recv().await {
                    match cmd {
                        WorkerCmd::PickDesktopBackup { operation } => {
                            backup_operation = Some(operation.clone());
                            let tx = gui_tx.clone();
                            let ctx = egui_ctx.clone();
                            tokio::task::spawn_blocking(move || {
                                let path = if operation.is_cancelled() {
                                    None
                                } else {
                                    super::attachments::pick_single_file()
                                };
                                let _ = tx.send(GuiEvent::BackupFileSelected { operation, path });
                                ctx.request_repaint();
                            });
                        }
                        WorkerCmd::RecoverDesktopBackupKey { path, operation } => {
                            backup_operation = Some(operation.clone());
                            let tx = gui_tx.clone();
                            let ctx = egui_ctx.clone();
                            let session = session.clone();
                            tokio::spawn(async move {
                                let valid = session.lock().await.login.as_ref()
                                    .is_some_and(|login| login.uin == operation.account_id);
                                let result = if valid && !operation.is_cancelled() {
                                    crate::backup_recovery::recover(path, &operation.cancelled).await
                                } else {
                                    Err("Đã hủy tìm khóa".into())
                                };
                                let _ = tx.send(GuiEvent::BackupKeyRecovered { operation, result });
                                ctx.request_repaint();
                            });
                        }
                        WorkerCmd::ImportDesktopBackup { path, key, operation } => {
                            use std::sync::atomic::Ordering;
                            if BACKUP_RUNNING.swap(true, Ordering::SeqCst) {
                                let _ = gui_tx.send(GuiEvent::BackupImportFinished {
                                    operation,
                                    result: Err("Đang có bản sao lưu khác được nhập".into()),
                                });
                                egui_ctx.request_repaint();
                                continue;
                            }

                            backup_operation = Some(operation.clone());
                            let tx = gui_tx.clone();
                            let ctx = egui_ctx.clone();
                            let session_clone = session.clone();
                            tokio::spawn(async move {
                                let valid = session_clone.lock().await.login.as_ref()
                                    .is_some_and(|login| login.uin == operation.account_id);
                                let result = if !valid {
                                    Err("Tài khoản đã thay đổi".into())
                                } else {
                                    let task = operation.clone();
                                    let progress_tx = tx.clone();
                                    let progress_ctx = ctx.clone();
                                    tokio::task::spawn_blocking(move || {
                                        if task.is_cancelled() {
                                            return Err("Đã hủy nhập bản sao lưu".into());
                                        }
                                        let file = std::fs::File::open(path).map_err(|_| "Không thể mở tệp sao lưu".to_string())?;
                                        let mut store = crate::store::MessageStore::open_for_backup_account(&task.account_id)
                                            .map_err(|_| "Không thể mở dữ liệu cục bộ".to_string())?;
                                        let report = crate::backup::import_encrypted_backup_with_progress(
                                            file, &key, &task.account_id, &mut store, &task.cancelled, &|phase| {
                                                let _ = progress_tx.send(GuiEvent::BackupProgress {
                                                    operation: task.clone(),
                                                    phase: phase.to_owned(),
                                                });
                                                progress_ctx.request_repaint();
                                            },
                                        ).map_err(|e| e.to_string())?;
                                        let mut threads = Vec::new();
                                        let refreshed = store.hydrate_threads(&mut threads, crate::store::MessageStore::PRELOAD_MSGS).is_ok();
                                        Ok((report, threads, refreshed))
                                    }).await.unwrap_or_else(|_| Err("Tác vụ nhập kết thúc ngoài dự kiến".into()))
                                };
                                // Wipe must see the import's terminal event before publishing its own.
                                let _ = tx.send(GuiEvent::BackupImportFinished { operation, result });
                                BACKUP_RUNNING.store(false, Ordering::SeqCst);
                                ctx.request_repaint();
                            });
                        }
                        WorkerCmd::PickOwnBackupDest { operation } => {
                            backup_operation = Some(operation.clone());
                            let tx = gui_tx.clone();
                            let ctx = egui_ctx.clone();
                            tokio::task::spawn_blocking(move || {
                                let path = if operation.is_cancelled() {
                                    None
                                } else {
                                    pick_own_backup_dest()
                                };
                                let _ = tx.send(GuiEvent::BackupFileSelected { operation, path });
                                ctx.request_repaint();
                            });
                        }
                        WorkerCmd::ExportOwnBackup { dest, password, operation } => {
                            use std::sync::atomic::Ordering;
                            if BACKUP_RUNNING.swap(true, Ordering::SeqCst) {
                                let _ = gui_tx.send(GuiEvent::BackupFileSelected {
                                    operation: operation.clone(),
                                    path: None,
                                });
                                let _ = gui_tx.send(GuiEvent::ScriptToast {
                                    thread_id: String::new(),
                                    message: "Không thể xuất bản sao lưu: Đang có tác vụ sao lưu khác".into(),
                                });
                                egui_ctx.request_repaint();
                                continue;
                            }
                            backup_operation = Some(operation.clone());
                            let tx = gui_tx.clone();
                            let ctx = egui_ctx.clone();
                            let session_clone = session.clone();
                            tokio::spawn(async move {
                                let valid = session_clone.lock().await.login.as_ref()
                                    .is_some_and(|login| login.uin == operation.account_id);
                                let result = if !valid {
                                    Err("Tài khoản đã thay đổi".into())
                                } else {
                                    let task = operation.clone();
                                    let progress_tx = tx.clone();
                                    let progress_ctx = ctx.clone();
                                    tokio::task::spawn_blocking(move || {
                                        if task.is_cancelled() {
                                            return Err("Đã hủy xuất bản sao lưu".to_string());
                                        }
                                        let store = crate::store::MessageStore::open_for_backup_account(&task.account_id)
                                            .map_err(|_| "Không thể mở dữ liệu cục bộ".to_string())?;
                                        let report = crate::backup::export_own_backup(
                                            &store,
                                            &task.account_id,
                                            password.as_str(),
                                            &dest,
                                            &task.cancelled,
                                            &|phase| {
                                                let _ = progress_tx.send(GuiEvent::BackupProgress {
                                                    operation: task.clone(),
                                                    phase: phase.to_owned(),
                                                });
                                                progress_ctx.request_repaint();
                                            },
                                        ).map_err(|e| e.to_string())?;
                                        Ok(report)
                                    }).await.unwrap_or_else(|_| Err("Tác vụ xuất kết thúc ngoài dự kiến".into()))
                                };
                                let message = match result {
                                    Ok(report) => format!(
                                        "Đã xuất bản sao lưu: {} tin nhắn, {} hội thoại, {} tệp phương tiện ({}).",
                                        report.messages,
                                        report.threads,
                                        report.media_files,
                                        report.dest.display()
                                    ),
                                    Err(error) => format!("Không thể xuất bản sao lưu: {error}"),
                                };
                                let _ = tx.send(GuiEvent::BackupFileSelected {
                                    operation: operation.clone(),
                                    path: None,
                                });
                                let _ = tx.send(GuiEvent::ScriptToast {
                                    thread_id: String::new(),
                                    message,
                                });
                                BACKUP_RUNNING.store(false, Ordering::SeqCst);
                                ctx.request_repaint();
                            });
                        }
                        WorkerCmd::PickOwnBackupSource { operation } => {
                            backup_operation = Some(operation.clone());
                            let tx = gui_tx.clone();
                            let ctx = egui_ctx.clone();
                            tokio::task::spawn_blocking(move || {
                                let path = if operation.is_cancelled() {
                                    None
                                } else {
                                    super::attachments::pick_single_file()
                                };
                                let _ = tx.send(GuiEvent::BackupFileSelected { operation, path });
                                ctx.request_repaint();
                            });
                        }
                        WorkerCmd::ImportOwnBackup { path, password, operation } => {
                            use std::sync::atomic::Ordering;
                            if BACKUP_RUNNING.swap(true, Ordering::SeqCst) {
                                let _ = gui_tx.send(GuiEvent::OwnBackupImported {
                                    operation,
                                    result: Err("Đang có tác vụ sao lưu khác".into()),
                                });
                                egui_ctx.request_repaint();
                                continue;
                            }
                            backup_operation = Some(operation.clone());
                            let tx = gui_tx.clone();
                            let ctx = egui_ctx.clone();
                            let session_clone = session.clone();
                            tokio::spawn(async move {
                                let valid = session_clone.lock().await.login.as_ref()
                                    .is_some_and(|login| login.uin == operation.account_id);
                                let result = if !valid {
                                    Err("Tài khoản đã thay đổi".into())
                                } else {
                                    let task = operation.clone();
                                    let progress_tx = tx.clone();
                                    let progress_ctx = ctx.clone();
                                    tokio::task::spawn_blocking(move || {
                                        if task.is_cancelled() {
                                            return Err("Đã hủy khôi phục bản sao lưu".to_string());
                                        }
                                        let file = std::fs::File::open(&path).map_err(|_| "Không thể mở tệp sao lưu".to_string())?;
                                        let input_len = file.metadata().map_err(|_| "Không thể mở tệp sao lưu".to_string())?.len();
                                        let mut store = crate::store::MessageStore::open_for_backup_account(&task.account_id)
                                            .map_err(|_| "Không thể mở dữ liệu cục bộ".to_string())?;
                                        let staging_dir = crate::storage_manager::storage_root();
                                        let report = crate::backup::import_own_backup(
                                            file,
                                            input_len,
                                            password.as_str(),
                                            &mut store,
                                            crate::backup::OwnBackupImportContext {
                                                account_id: &task.account_id,
                                                staging_dir: &staging_dir,
                                                cancel: &task.cancelled,
                                                progress: &|phase| {
                                                    let _ = progress_tx.send(GuiEvent::BackupProgress {
                                                        operation: task.clone(),
                                                        phase: phase.to_owned(),
                                                    });
                                                    progress_ctx.request_repaint();
                                                },
                                            },
                                        ).map_err(|e| e.to_string())?;
                                        let mut threads = Vec::new();
                                        let refreshed = store.hydrate_threads(&mut threads, crate::store::MessageStore::PRELOAD_MSGS).is_ok();
                                        Ok((report, threads, refreshed))
                                    }).await.unwrap_or_else(|_| Err("Tác vụ khôi phục kết thúc ngoài dự kiến".into()))
                                };
                                let _ = tx.send(GuiEvent::OwnBackupImported { operation, result });
                                BACKUP_RUNNING.store(false, Ordering::SeqCst);
                                ctx.request_repaint();
                            });
                        }
                        WorkerCmd::ReadNotificationAuthorization { request_id }
                        | WorkerCmd::RequestNotificationAuthorization { request_id } => {
                            let request = matches!(
                                cmd, WorkerCmd::RequestNotificationAuthorization { .. }
                            );
                            let tx = gui_tx.clone();
                            tokio::spawn(async move {
                                let result = if request {
                                    crate::native_notifications::request_if_user_action(true).await
                                } else {
                                    crate::native_notifications::status().await
                                };
                                // Closing the UI receiver is normal during shutdown.
                                let _ = tx.send(GuiEvent::NotificationAuthorization {
                                    request_id, result,
                                });
                            });
                        }
                        WorkerCmd::PersistThreads {
                            uin,
                            epoch,
                            threads: threads_snapshot,
                        } => {
                            if !crate::account_manager::is_safe_uin(&uin)
                                || uin != crate::account_manager::active_uin()
                                || epoch != crate::account_manager::account_epoch()
                            {
                                continue;
                            }
                            let scope =
                                crate::scheduler::ScheduledDispatchScope::capture_for_account(
                                    &uin,
                                );
                            let _ = persist_tx.send((uin, epoch, scope, threads_snapshot));
                        }
                        WorkerCmd::SaveDraft {
                            uin,
                            thread_id,
                            text,
                            reply_ref,
                        } => {
                            if crate::account_manager::is_safe_uin(&uin) {
                                let _ = draft_tx.send(DraftWrite::Draft {
                                    uin,
                                    thread_id,
                                    text,
                                    reply_ref,
                                });
                            }
                        }
                        WorkerCmd::FlushDrafts { ack } => {
                            let _ = draft_tx.send(DraftWrite::Flush(ack));
                        }
                        WorkerCmd::LoadDraft { uin, thread_id } => {
                            let tx = gui_tx.clone();
                            let ctx = egui_ctx.clone();
                            tokio::task::spawn_blocking(move || {
                                let mut text = String::new();
                                let mut reply_ref = String::new();
                                if crate::account_manager::is_safe_uin(&uin) {
                                    let db = crate::store::db_path_for_account(&uin);
                                    match crate::store::MessageStore::open(&db) {
                                        Ok(store) => {
                                            if let Some(draft) = store.get_draft(&thread_id) {
                                                text = draft.text;
                                                reply_ref = draft.reply_ref;
                                            }
                                        }
                                        Err(err) => {
                                            crate::logger::log_error(
                                                "gui::worker::LoadDraft",
                                                &err.to_string(),
                                            );
                                        }
                                    }
                                }
                                let _ = tx.send(GuiEvent::DraftRestored {
                                    account: uin,
                                    thread_id,
                                    text,
                                    reply_ref,
                                });
                                ctx.request_repaint();
                            });
                        }
                        WorkerCmd::SetMessageStarred {
                            uin,
                            epoch,
                            thread_id,
                            msg_id,
                            starred,
                        } => {
                            let _ = star_tx.send(StarWrite {
                                uin,
                                epoch,
                                thread_id,
                                msg_id,
                                starred,
                            });
                        }
                        WorkerCmd::Logout => {
                            if let Some(operation) = backup_operation.take() {
                                operation.cancel();
                            }
                            let cur_uin = {
                                let s = session.lock().await;
                                s.login.as_ref().map(|l| l.uin.clone()).unwrap_or_default()
                            };
                            if !cur_uin.is_empty() {
                                // Snapshot acc cũ vào accounts/ trước khi QR acc mới đè session.json (#1008).
                                let _ = crate::account_manager::save_current_account_snapshot(&cur_uin);
                            }
                            abort_pending_login_tasks(
                                &mut current_qr_task,
                                &mut current_password_task,
                            );
                            let _ = std::fs::remove_file("session.json");
                            crate::account_manager::set_active_uin("");
                            crate::logger::clear_error_ring();
                            reset_worker_session_state(&session, &poll_state, &ctrl_poll_state)
                                .await;
                            let _ = gui_tx.send(GuiEvent::LoggedOut);
                            egui_ctx.request_repaint();
                        }
                        WorkerCmd::ForgetLockAndSignOutAll => {
                            if let Some(operation) = backup_operation.take() {
                                operation.cancel();
                            }
                            crate::logger::clear_error_ring();
                            forget_lock_and_sign_out_all(
                                &mut current_qr_task,
                                &mut current_password_task,
                                &call_bridge,
                                &session,
                                &poll_state,
                                &ctrl_poll_state,
                                &gui_tx,
                                &egui_ctx,
                            )
                            .await;
                        }
                        WorkerCmd::SwitchAccount { target_uin } => {
                            if let Some(operation) = backup_operation.take() {
                                operation.cancel();
                            }
                            // A login left pending by "add account" must not sign in
                            // after the user went back to an existing account.
                            QR_LOGIN_ACTIVE.store(false, std::sync::atomic::Ordering::SeqCst);
                            if let Some(task) = current_qr_task.take() {
                                task.abort();
                            }
                            if let Some(task) = current_password_task.take() {
                                task.abort();
                            }
                            let cur_uin = {
                                let s = session.lock().await;
                                s.login.as_ref().map(|l| l.uin.clone()).unwrap_or_default()
                            };
                            if let Err(e) = crate::account_manager::switch_to_account(&cur_uin, &target_uin) {
                                let _ = gui_tx.send(GuiEvent::AccountSwitchFailed(format!(
                                    "⚠️ Lỗi chuyển tài khoản: {e}"
                                )));
                                egui_ctx.request_repaint();
                            } else {
                                if let Ok(mut kt) = KNOWN_THREADS.lock() {
                                    *kt = (String::new(), 0, Vec::new());
                                }
                                if let Ok(mut vt) = VANISH_THREADS.lock() {
                                    *vt = (String::new(), 0, Vec::new());
                                }
                                reset_archived_chat_version();
                                crate::history_sync::reset_for_account_switch();
                                let mut s = session.lock().await;
                                if s.load_from_file("session.json").is_ok() {
                                    let session_expired = s.is_expired_marked();
                                    let uin = s.login.as_ref().map(|l| l.uin.clone()).unwrap_or_default();
                                    let name = s.login.as_ref().map(|l| l.display_name.clone()).unwrap_or_default();
                                    let ava = s.login.as_ref().and_then(|l| if l.avatar.is_empty() { None } else { Some(l.avatar.clone()) });
                                    let send2me_id = s.login.as_ref().map(|l| l.send2me_id.clone()).unwrap_or_default();
                                    crate::account_manager::set_active_uin(&uin);
                                    crate::logger::clear_error_ring();
                                    let epoch = crate::account_manager::account_epoch();
                                    reset_archived_chat_version();
                                    drop(s);
                                    bump_poll_reset_epoch();
                                    *poll_state.lock().await = crate::chat::PollState::default();
                                    *ctrl_poll_state.lock().await = crate::call::CtrlPollState::default();
                                    crate::background_accounts::request_reconcile();
                                    let threads = tokio::task::spawn_blocking({
                                        let uin = uin.clone();
                                        let send2me_id = send2me_id.clone();
                                        let gui_tx = gui_tx.clone();
                                        move || {
                                            crate::chat::with_account_storage_lock(|| {
                                                let mut list = load_available_gui_threads(
                                                    &uin,
                                                    &send2me_id,
                                                    &gui_tx,
                                                );
                                                let db_path = crate::store::db_path_for_account(&uin);
                                                if let Ok(mut store) =
                                                    crate::store::MessageStore::open(&db_path)
                                                {
                                                    if store.ensure_storage_owner(&uin).is_ok() {
                                                        let _ = store.hydrate_threads(&mut list, 50);
                                                    }
                                                }
                                                list
                                            })
                                        }
                                    })
                                    .await
                                    .unwrap_or_default();
                                    let _ = gui_tx.send(GuiEvent::AccountSwitched {
                                        uin: uin.clone(),
                                        epoch,
                                        name: name.clone(),
                                        avatar: ava,
                                        send2me_id,
                                        threads,
                                    });
                                    if session_expired {
                                        let _ = gui_tx.send(GuiEvent::SessionExpired(
                                            expired_saved_session_message(&uin, &name),
                                        ));
                                        QR_LOGIN_ACTIVE.store(true, std::sync::atomic::Ordering::SeqCst);
                                        if let Some(tx) = WORKER_TX.get() {
                                            let _ = tx.send(WorkerCmd::RequestQr);
                                        }
                                    }
                                } else {
                                    let _ = gui_tx.send(GuiEvent::AccountSwitchFailed(
                                        "⚠️ Không đọc được phiên tài khoản đã lưu".to_owned(),
                                    ));
                                }
                                egui_ctx.request_repaint();
                            }
                        }
                        WorkerCmd::WipeLocalData => {
                            if let Some(operation) = backup_operation.take() {
                                operation.cancel();
                            }
                            while BACKUP_RUNNING.load(std::sync::atomic::Ordering::SeqCst) {
                                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                            }
                            crate::history_sync::PHONE_SYNC_CANCEL
                                .store(true, std::sync::atomic::Ordering::SeqCst);
                            if let Some(active_sid) = crate::history_sync::active_v2_sync_id() {
                                let _ = crate::sync_state::SyncSessionRegistry::global()
                                    .remove_session(&active_sid);
                                crate::history_sync::remove_sync_v2_session(&active_sid);
                                crate::history_sync::set_active_v2_sync_id(None);
                                if crate::history_sync::mark_stale_sync_v2_disposed(&active_sid) {
                                    crate::socket::send_sync_ack_delete(
                                        &active_sid,
                                        crate::socket::SYNC_DISPOSE_USER_CANCEL,
                                    );
                                }
                            }
                            for _ in 0..50 {
                                if !crate::history_sync::PHONE_SYNC_RUNNING
                                    .load(std::sync::atomic::Ordering::SeqCst)
                                {
                                    break;
                                }
                                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                            }
                            crate::history_sync::reset_for_account_switch();
                            let _batch_guard =
                                crate::history_sync::sync_v2_batch_lock().lock().await;
                            let cur_uin = {
                                let s = session.lock().await;
                                s.login.as_ref().map(|l| l.uin.clone()).unwrap_or_default()
                            };
                            {
                                let _wipe_lock = history_wipe_gate
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                history_wipe_gen
                                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                let _data_wipe = if crate::account_manager::is_safe_uin(&cur_uin) {
                                    match crate::account_manager::begin_local_data_wipe(&cur_uin) {
                                        Ok(guard) => Some(guard),
                                        Err(e) => {
                                            crate::logger::log_error(
                                                "gui::wipe_local_data",
                                                &e.to_string(),
                                            );
                                            egui_ctx.request_repaint();
                                            continue;
                                        }
                                    }
                                } else {
                                    None
                                };
                                if crate::account_manager::is_safe_uin(&cur_uin) {
                                    let db = crate::store::db_path_for_account(&cur_uin);
                                    let _ = std::fs::remove_file(&db);
                                    let _ = std::fs::remove_file(format!("{db}-wal"));
                                    let _ = std::fs::remove_file(format!("{db}-shm"));
                                    let _ = std::fs::remove_file(
                                        crate::account_manager::threads_snapshot_path(&cur_uin),
                                    );
                                    let _ = std::fs::remove_file(
                                        crate::account_manager::pending_threads_snapshot_path(
                                            &cur_uin,
                                        ),
                                    );
                                }
                                crate::account_manager::remove_legacy_shared_caches();
                                history_cloud_resume
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .clear();
                                history_db_min_window
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .clear();
                                history_pending_persist
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .clear();
                                let _ = gui_tx.send(GuiEvent::LocalDataWiped);
                            }
                            egui_ctx.request_repaint();
                        }
                        WorkerCmd::RefreshBoardPins {
                            thread_id,
                            is_group,
                        } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                let result =
                                    crate::chat::list_board_topics(&s, &thread_id, is_group).await;
                                let (topics, error) = match result {
                                    Ok(list) => (list, None),
                                    Err(e) => (Vec::new(), Some(e.to_string())),
                                };
                                let _ = gui_tx_clone.send(GuiEvent::BoardPinsUpdated {
                                    thread_id,
                                    topics,
                                    error,
                                });
                            });
                        }
                        WorkerCmd::FetchPoll { poll_id } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                let result = tokio::time::timeout(
                                    Duration::from_secs(20),
                                    crate::chat::get_poll_detail(&s, &poll_id),
                                )
                                .await
                                .unwrap_or_else(|_| Err(anyhow::anyhow!("hết thời gian chờ")))
                                .map_err(|e| e.to_string());
                                let _ =
                                    gui_tx_clone.send(GuiEvent::PollDetailLoaded { poll_id, result });
                                ctx.request_repaint();
                            });
                        }
                        WorkerCmd::VotePoll {
                            poll_id,
                            option_ids,
                        } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                // A vote is not retried: resending after a timeout could
                                // apply a selection the user has since changed.
                                let result = tokio::time::timeout(
                                    Duration::from_secs(20),
                                    crate::chat::vote_poll(&s, &poll_id, &option_ids),
                                )
                                .await
                                .unwrap_or_else(|_| Err(anyhow::anyhow!("hết thời gian chờ")))
                                .map_err(|e| e.to_string());
                                let voted = result.is_ok();
                                let _ = gui_tx_clone.send(GuiEvent::PollVoted {
                                    poll_id: poll_id.clone(),
                                    result,
                                });
                                ctx.request_repaint();
                                if voted {
                                    let result = tokio::time::timeout(
                                        Duration::from_secs(20),
                                        crate::chat::get_poll_detail(&s, &poll_id),
                                    )
                                    .await
                                    .unwrap_or_else(|_| Err(anyhow::anyhow!("hết thời gian chờ")))
                                    .map_err(|e| e.to_string());
                                    let _ = gui_tx_clone
                                        .send(GuiEvent::PollDetailLoaded { poll_id, result });
                                    ctx.request_repaint();
                                }
                            });
                        }
                        WorkerCmd::CreatePoll { thread_id, draft } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                let result = tokio::time::timeout(
                                    Duration::from_secs(20),
                                    crate::chat::create_poll(&s, &thread_id, &draft),
                                )
                                .await
                                .unwrap_or_else(|_| Err(anyhow::anyhow!("hết thời gian chờ")))
                                .map_err(|e| e.to_string());
                                let _ = gui_tx_clone
                                    .send(GuiEvent::PollCreated { thread_id, result });
                                ctx.request_repaint();
                            });
                        }
                        WorkerCmd::SharePoll { poll_id } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                let result = tokio::time::timeout(
                                    Duration::from_secs(20),
                                    crate::chat::share_poll(&s, &poll_id),
                                )
                                .await
                                .unwrap_or_else(|_| Err(anyhow::anyhow!("hết thời gian chờ")))
                                .map_err(|e| e.to_string());
                                let _ = gui_tx_clone.send(GuiEvent::PollShared {
                                    poll_id,
                                    result,
                                });
                                ctx.request_repaint();
                            });
                        }
                        WorkerCmd::LockPoll { poll_id } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                let result = tokio::time::timeout(
                                    Duration::from_secs(20),
                                    crate::chat::lock_poll(&s, &poll_id),
                                )
                                .await
                                .unwrap_or_else(|_| Err(anyhow::anyhow!("hết thời gian chờ")))
                                .map_err(|e| e.to_string());
                                let locked = result.is_ok();
                                let _ = gui_tx_clone.send(GuiEvent::PollLocked {
                                    poll_id: poll_id.clone(),
                                    result,
                                });
                                ctx.request_repaint();
                                if locked {
                                    let result = tokio::time::timeout(
                                        Duration::from_secs(20),
                                        crate::chat::get_poll_detail(&s, &poll_id),
                                    )
                                    .await
                                    .unwrap_or_else(|_| Err(anyhow::anyhow!("hết thời gian chờ")))
                                    .map_err(|e| e.to_string());
                                    let _ = gui_tx_clone
                                        .send(GuiEvent::PollDetailLoaded { poll_id, result });
                                    ctx.request_repaint();
                                }
                            });
                        }
                        WorkerCmd::AddPollOption {
                            poll_id,
                            content,
                            voted_option_ids,
                        } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                let result = tokio::time::timeout(
                                    Duration::from_secs(20),
                                    crate::chat::add_poll_option(
                                        &s,
                                        &poll_id,
                                        &content,
                                        &voted_option_ids,
                                    ),
                                )
                                .await
                                .unwrap_or_else(|_| Err(anyhow::anyhow!("hết thời gian chờ")))
                                .map_err(|e| e.to_string());
                                let added = result.is_ok();
                                let _ = gui_tx_clone.send(GuiEvent::PollOptionAdded {
                                    poll_id: poll_id.clone(),
                                    result,
                                });
                                ctx.request_repaint();
                                if added {
                                    let result = tokio::time::timeout(
                                        Duration::from_secs(20),
                                        crate::chat::get_poll_detail(&s, &poll_id),
                                    )
                                    .await
                                    .unwrap_or_else(|_| Err(anyhow::anyhow!("hết thời gian chờ")))
                                    .map_err(|e| e.to_string());
                                    let _ = gui_tx_clone
                                        .send(GuiEvent::PollDetailLoaded { poll_id, result });
                                    ctx.request_repaint();
                                }
                            });
                        }
                        WorkerCmd::PinMessage {
                            thread_id,
                            is_group,
                            msg,
                            pin,
                            topic_id,
                        } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                let result = if pin {
                                    crate::chat::pin_message(&s, &thread_id, is_group, &msg).await
                                } else {
                                    crate::chat::unpin_message(&s, &thread_id, is_group, &topic_id)
                                        .await
                                };
                                match result {
                                    Ok(v) => {
                                        // The server answers with the board topic; keep its id so a
                                        // later unpin targets the right item. `data` may be a JSON
                                        // object or a JSON string, depending on the endpoint.
                                        let data = match v.get("data") {
                                            Some(serde_json::Value::String(txt)) => {
                                                serde_json::from_str::<serde_json::Value>(txt)
                                                    .unwrap_or(serde_json::Value::Null)
                                            }
                                            Some(other) => other.clone(),
                                            None => serde_json::Value::Null,
                                        };
                                        let pick = |val: &serde_json::Value| {
                                            val.as_str()
                                                .map(str::to_string)
                                                .or_else(|| val.as_i64().map(|n| n.to_string()))
                                        };
                                        let topic = pick(&data)
                                            .or_else(|| data.pointer("/topic/id").and_then(pick))
                                            .or_else(|| data.pointer("/id").and_then(pick))
                                            .or_else(|| data.pointer("/topicId").and_then(pick))
                                            .unwrap_or_default();
                                        let _ = gui_tx_clone.send(GuiEvent::MessagePinResult {
                                            thread_id,
                                            msg_id: msg.id.clone(),
                                            pin,
                                            topic_id: topic,
                                            error: None,
                                        });
                                    }
                                    Err(e) => {
                                        let _ = gui_tx_clone.send(GuiEvent::MessagePinResult {
                                            thread_id,
                                            msg_id: msg.id.clone(),
                                            pin,
                                            topic_id: String::new(),
                                            error: Some(e.to_string()),
                                        });
                                    }
                                }
                            });
                        }
                        WorkerCmd::PinThread {
                            thread_id,
                            is_group,
                            pin,
                            op_seq,
                        } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                run_thread_flag_mutation(
                                    &s,
                                    &gui_tx_clone,
                                    &ctx_clone,
                                    ThreadFlagOp::Pin,
                                    thread_id,
                                    is_group,
                                    pin,
                                    op_seq,
                                )
                                .await;
                            });
                        }
                        WorkerCmd::MarkThreadUnread {
                            thread_id,
                            is_group,
                            unread,
                            op_seq,
                        } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                run_thread_flag_mutation(
                                    &s,
                                    &gui_tx_clone,
                                    &ctx_clone,
                                    ThreadFlagOp::MarkUnread,
                                    thread_id,
                                    is_group,
                                    unread,
                                    op_seq,
                                )
                                .await;
                            });
                        }
                        WorkerCmd::MuteThread {
                            thread_id,
                            is_group,
                            duration_sec,
                            mute,
                        } => {
                            bump_mute_sync_epoch();
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                let action_epoch = crate::account_manager::account_epoch();
                                let action_uin = s
                                    .login
                                    .as_ref()
                                    .map(|l| l.uin.clone())
                                    .unwrap_or_default();
                                let action_now = crate::login::unix_now() as i64;
                                let set_ok = match crate::chat::set_mute_conversation(
                                    &s,
                                    &thread_id,
                                    is_group,
                                    duration_sec,
                                    mute,
                                )
                                .await
                                {
                                    Ok(resp) => {
                                        if let Some(code) = resp_error_code(&resp) {
                                            let msg = format!(
                                                "Cập nhật thông báo thất bại (mã {code})"
                                            );
                                            crate::logger::log_error("gui::mute", &msg);
                                            let _ = gui_tx_clone
                                                .send(GuiEvent::StatusUpdate(msg));
                                            ctx_clone.request_repaint();
                                            false
                                        } else {
                                            true
                                        }
                                    }
                                    Err(err) => {
                                        let msg = format!("Cập nhật thông báo thất bại: {err}");
                                        crate::logger::log_error("gui::mute", &msg);
                                        let _ = gui_tx_clone.send(GuiEvent::StatusUpdate(msg));
                                        ctx_clone.request_repaint();
                                        false
                                    }
                                };
                                let post_write_epoch = bump_mute_sync_epoch();
                                if let Ok(mute_resp) = crate::chat::get_mute_conversations(&s).await
                                {
                                    if resp_error_code(&mute_resp).is_none()
                                        && session_matches_activation(
                                            &s, &action_uin, action_epoch,
                                        )
                                        && MUTE_SYNC_EPOCH
                                            .load(std::sync::atomic::Ordering::SeqCst)
                                            == post_write_epoch
                                    {
                                        let sync_now = crate::login::unix_now() as i64;
                                        if let Some(mut mute_map) = crate::unread::extract_mute_map(
                                            &mute_resp,
                                            sync_now,
                                        ) {
                                            if set_ok {
                                                crate::unread::reconcile_post_setmute_snapshot(
                                                    &mut mute_map,
                                                    &thread_id,
                                                    is_group,
                                                    mute,
                                                    duration_sec,
                                                    action_now,
                                                );
                                            }
                                            let _ = gui_tx_clone.send(GuiEvent::MuteSnapshotSynced {
                                                account: action_uin,
                                                epoch: action_epoch,
                                                mute_map,
                                            });
                                            ctx_clone.request_repaint();
                                        }
                                    }
                                }
                            });
                        }
                        WorkerCmd::HideThread {
                            thread_id,
                            is_group,
                            hide,
                            op_seq,
                        } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                run_thread_flag_mutation(
                                    &s,
                                    &gui_tx_clone,
                                    &ctx_clone,
                                    ThreadFlagOp::Hide,
                                    thread_id,
                                    is_group,
                                    hide,
                                    op_seq,
                                )
                                .await;
                            });
                        }
                        WorkerCmd::SetSplitPriorityInbox {
                            uin,
                            activation_gen,
                            enabled,
                            previous,
                            op_seq,
                        } => {
                            ARCHIVED_STATUS_EPOCH
                                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            let _ = archived_status_tx.send(ArchivedStatusMutationCmd {
                                uin,
                                activation_gen,
                                enabled,
                                previous,
                                op_seq,
                            });
                        }
                        WorkerCmd::UpdateArchivedThread {
                            uin,
                            activation_gen,
                            thread_id,
                            is_group,
                            archive,
                            previous_archived,
                            version,
                            op_seq,
                        } => {
                            ARCHIVED_LIST_EPOCH.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            let _ = archived_update_tx.send(ArchivedThreadMutationCmd {
                                uin,
                                activation_gen,
                                thread_id,
                                is_group,
                                archive,
                                previous_archived,
                                version,
                                op_seq,
                            });
                        }
                        WorkerCmd::SetThreadVanish {
                            thread_id,
                            duration_sec,
                        } => {
                            // Vanish là local-only: không gọi server, chỉ persist SQLite + báo GUI
                            // để apply ngay vào thread đang hiển thị. Ghi vào BOTH DB:
                            // account DB (theo uin, nguồn thật cho sweep/hydrate) VÀ
                            // active `zalo_history.db` (worker sweep/hydrate đọc path này;
                            // chỉ ghi history DB thì sweep skip vì active DB không có
                            // setting → tin đủ hạn vẫn hiển thị, #1156). Lỗi persist
                            // chỉ log, GUI vẫn giữ trạng thái RAM.
                            let db_path = {
                                let s = session.lock().await;
                                let uin =
                                    s.login.as_ref().map(|l| l.uin.clone()).unwrap_or_default();
                                crate::store::db_path_for_account(&uin)
                            };
                            let now_sec = crate::login::unix_now();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::task::spawn_blocking(move || {
                                if let Ok(mut store) =
                                    crate::store::MessageStore::open(&db_path)
                                {
                                    if duration_sec > 0 {
                                        let _ = store.upsert_thread_vanish(
                                            &thread_id,
                                            duration_sec,
                                            now_sec,
                                        );
                                    } else {
                                        let _ = store
                                            .upsert_thread_vanish(&thread_id, 0, 0);
                                    }
                                }
                                let _ = gui_tx_clone.send(GuiEvent::VanishSettingChanged {
                                    thread_id,
                                    duration_sec,
                                    started_at_sec: if duration_sec > 0 {
                                        now_sec
                                    } else {
                                        0
                                    },
                                });
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::DeleteThread {
                            thread_id,
                            is_group,
                            last_cli_msg_id,
                        } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                let error =
                                    crate::chat::delete_conversation(
                                        &s,
                                        &thread_id,
                                        is_group,
                                        &last_cli_msg_id,
                                    )
                                    .await
                                    .err()
                                    .map(|e| e.to_string());
                                let _ = gui_tx_clone.send(GuiEvent::ThreadDeleted {
                                    thread_id,
                                    is_group,
                                    error,
                                });
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::LeaveGroup {
                            uin,
                            activation_gen,
                            group_id,
                            silent,
                        } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let egui_ctx_clone = egui_ctx.clone();
                            let gid = group_id.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                if !session_matches_activation(&s, &uin, activation_gen) {
                                    return;
                                }
                                let res = crate::chat::leave_group(&s, &gid, silent).await;
                                if !session_matches_activation(&s, &uin, activation_gen) {
                                    return;
                                }
                                match res {
                                    Ok(_) => {
                                        mark_roster_dirty();
                                        let _ = gui_tx_clone.send(GuiEvent::GroupLeft {
                                            uin,
                                            activation_gen,
                                            group_id: gid,
                                            success: true,
                                            error: None,
                                        });
                                        egui_ctx_clone.request_repaint();
                                    }
                                    Err(e) => {
                                        let _ = gui_tx_clone.send(GuiEvent::GroupLeft {
                                            uin,
                                            activation_gen,
                                            group_id: gid,
                                            success: false,
                                            error: Some(e.to_string()),
                                        });
                                        egui_ctx_clone.request_repaint();
                                    }
                                }
                            });
                        }
                        WorkerCmd::RequestQr => {
                            if let Some(rem) = qr_cooldown_remaining_secs() {
                                let _ = gui_tx.send(GuiEvent::QrFailed(format!(
                                    "Zalo đang giới hạn tạo mã QR — vui lòng đợi {rem} giây rồi thử lại (18012)"
                                )));
                                egui_ctx.request_repaint();
                                continue;
                            }
                            QR_LOGIN_ACTIVE.store(true, std::sync::atomic::Ordering::SeqCst);
                            crate::account_manager::set_active_uin("");
                            reset_archived_chat_version();
                            if let Some(task) = current_qr_task.take() {
                                task.abort();
                            }
                            let session_clone = session.clone();
                            let poll_clone = poll_state.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();

                            let handle = tokio::spawn(async move {
                                {
                                    let mut s = session_clone.lock().await;
                                    s.logout();
                                }
                                {
                                    let mut ps = poll_clone.lock().await;
                                    *ps = crate::chat::PollState::default();
                                }
                                let _ = gui_tx_clone
                                    .send(GuiEvent::StatusUpdate("Đang xin mã QR mới…".into()));
                                ctx_clone.request_repaint();

                                let s_snap = { session_clone.lock().await.clone() };
                                let q_res = crate::qr::request_qr(&s_snap, "vi").await;

                                match q_res {
                                    Ok(q) => {
                                        let Some(img) = build_qr_color_image(&q) else {
                                            let _ = gui_tx_clone.send(GuiEvent::QrFailed(
                                                "Không thể tạo ảnh mã QR từ phản hồi máy chủ".into(),
                                            ));
                                            ctx_clone.request_repaint();
                                            return;
                                        };
                                        let _ = gui_tx_clone.send(GuiEvent::QrReady {
                                            qr_login: q.clone(),
                                            qr_image: img,
                                        });
                                        ctx_clone.request_repaint();

                                        match crate::qr::wait_for_scan(&s_snap, &q).await {
                                            Ok(scanned) => {
                                                let scanned_name = scanned
                                                    .get("display_name")
                                                    .or_else(|| scanned.get("displayName"))
                                                    .and_then(|v| v.as_str())
                                                    .map(str::trim)
                                                    .unwrap_or_default()
                                                    .to_string();
                                                let scanned_avatar = scanned
                                                    .get("avatar")
                                                    .and_then(|v| v.as_str())
                                                    .map(str::trim)
                                                    .unwrap_or_default()
                                                    .to_string();
                                                let name = if scanned_name.is_empty() {
                                                    "Zalo User"
                                                } else {
                                                    scanned_name.as_str()
                                                };
                                                let _ =
                                                    gui_tx_clone.send(GuiEvent::QrScanned {
                                                        name: name.to_string(),
                                                    });
                                                ctx_clone.request_repaint();

                                                match crate::qr::confirm(&s_snap, &q).await {
                                                    Ok(resp) => {
                                                        QR_LOGIN_ACTIVE.store(false, std::sync::atomic::Ordering::SeqCst);
                                                        bump_poll_reset_epoch();
                                                        let mut s = session_clone.lock().await;
                                                        if let Some(sek) =
                                                            crate::qr::extract_zpw_sek(&resp)
                                                        {
                                                            s.set_zpw_sek(sek);
                                                        }
                                                        if let Some(data) = resp.get("data") {
                                                            crate::login::apply_login_config(
                                                                &mut s, data,
                                                            );
                                                        }
                                                        let _ = s.save_to_file("session.json");

                                                        if let Ok(info) =
                                                            crate::login::get_login_info(&s).await
                                                        {
                                                            if let Some(cfg) = info.get("data") {
                                                                crate::login::apply_login_config(
                                                                    &mut s, cfg,
                                                                );
                                                                s.apply_server_info(cfg);
                                                            }
                                                        }
                                                        let _ = s.sync_profile_me().await;
                                                        // name; the scan result already named the
                                                        // account, so keep it rather than leaving
                                                        // the account labelled by its id.
                                                        if let Some(ref mut li) = s.login {
                                                            if li.display_name.trim().is_empty() {
                                                                li.display_name = scanned_name.clone();
                                                            }
                                                            if li.avatar.trim().is_empty() {
                                                                li.avatar = scanned_avatar.clone();
                                                            }
                                                        }
                                                        let _ = s.save_to_file("session.json");

                                                        let uin = s
                                                            .login
                                                            .as_ref()
                                                            .map(|l| l.uin.clone())
                                                            .unwrap_or_default();
                                                        crate::account_manager::set_active_uin(&uin);
                                                        if crate::account_manager::is_safe_uin(&uin) {
                                                            let finalize_uin = uin.clone();
                                                            let _ = tokio::task::spawn_blocking(move || {
                                                                if let Err(error) =
                                                                    crate::account_manager::finalize_interrupted_local_data_wipe(
                                                                        &finalize_uin,
                                                                    )
                                                                {
                                                                    crate::logger::log_error(
                                                                        "gui::worker::finalize_local_data_wipe",
                                                                        &error.to_string(),
                                                                    );
                                                                }
                                                            })
                                                            .await;
                                                        }
                                                        let login_epoch =
                                                            crate::account_manager::account_epoch();
                                                        let login_scope =
                                                            crate::scheduler::ScheduledDispatchScope::capture();
                                                        reset_archived_chat_version();
                                                        crate::history_sync::reset_for_account_switch();
                                                        if let Ok(mut kt) = KNOWN_THREADS.lock() {
                                                            *kt = (String::new(), 0, Vec::new());
                                                        }
                                                        if let Ok(mut vt) = VANISH_THREADS.lock() {
                                                            *vt = (String::new(), 0, Vec::new());
                                                        }
                                                        // Best effort: list the account in the
                                                        // account menu before its first switch.
                                                        let _ = crate::account_manager::save_current_account_snapshot(&uin);
                                                        crate::background_accounts::request_reconcile();
                                                        let dname = s
                                                            .login
                                                            .as_ref()
                                                            .map(|l| l.display_name.clone())
                                                            .unwrap_or_default();
                                                        let u_ava = s
                                                            .login
                                                            .as_ref()
                                                            .map(|l| l.avatar.clone())
                                                            .filter(|a| !a.is_empty());
                                                        let _ = gui_tx_clone.send(
                                                            GuiEvent::LoginSuccess {
                                                                name: dname,
                                                                uin: uin.clone(),
                                                                avatar: u_ava,
                                                            },
                                                        );
                                                        ctx_clone.request_repaint();

                                                        let mut list: Vec<Thread> = Vec::new();
                                                        let mut positions = ThreadPositions::from_list(&list);
                                                        if let Ok(friends) =
                                                            crate::chat::get_friends(&s).await
                                                        {
                                                            let friend_ids: std::collections::HashSet<String> = friends
                                                                .iter()
                                                                .filter(|ft| ft.presentation.is_friend == Some(true))
                                                                .map(|ft| ft.id.clone())
                                                                .collect();
                                                            for ft in friends {
                                                                if let Some(idx) = positions.get(&ft.id) {
                                                                    let ex = &mut list[idx];
                                                                    crate::chat::adopt_thread_name(
                                                                        ex,
                                                                        ft.name,
                                                                        ft.presentation.contact_name,
                                                                    );
                                                                    if crate::chat::should_replace_avatar(
                                                                        ex.avatar.as_deref(),
                                                                        ft.avatar.as_deref(),
                                                                    ) {
                                                                        ex.avatar = ft.avatar;
                                                                    }
                                                                    ex.is_group =
                                                                        ex.is_group || ft.is_group;
                                                                    if ft.presentation.is_friend.is_some() {
                                                                        ex.presentation.is_friend = ft.presentation.is_friend;
                                                                    }
                                                                } else {
                                                                    positions.push(&mut list, ft);
                                                                }
                                                            }
                                                            if !friend_ids.is_empty() {
                                                                let s2m = s.login.as_ref().map(|l| l.send2me_id.as_str()).unwrap_or_default();
                                                                for t in &mut list {
                                                                    if !t.is_group && !crate::chat::is_cloud_thread(t, s2m) && !crate::chat::is_oa_or_system_thread(t) {
                                                                        t.presentation.is_friend = Some(friend_ids.contains(&t.id));
                                                                    }
                                                                }
                                                                if session_matches_activation(&s, &uin, login_epoch) {
                                                                    let _ = gui_tx_clone.send(GuiEvent::FriendsLoaded {
                                                                        account: uin.clone(),
                                                                        epoch: login_epoch,
                                                                        ids: friend_ids,
                                                                    });
                                                                }
                                                            }
                                                        }
                                                        if let Ok(groups) =
                                                            crate::chat::get_groups(&s).await
                                                        {
                                                            for gt in groups {
                                                                if let Some(idx) = positions.get(&gt.id) {
                                                                    let ex = &mut list[idx];
                                                                    if !gt.name.is_empty() {
                                                                        ex.name = gt.name;
                                                                    }
                                                                    if crate::chat::should_replace_avatar(
                                                                        ex.avatar.as_deref(),
                                                                        gt.avatar.as_deref(),
                                                                    ) {
                                                                        ex.avatar = gt.avatar;
                                                                    }
                                                                    ex.presentation.posting_restricted = gt.presentation.posting_restricted;
                                                                    ex.is_group = true;
                                                                } else {
                                                                    positions.push(&mut list, gt);
                                                                }
                                                            }
                                                        }
                                                        let db_path = crate::store::db_path_for_account(&uin);
                                                        crate::store::load_history_into_threads(
                                                            &db_path,
                                                            &mut list,
                                                            crate::store::MessageStore::PRELOAD_MSGS,
                                                        );
                                                        {
                                                            let mut ps = poll_clone.lock().await;
                                                            let _ = crate::chat::poll_new_messages_scoped(
                                                                &s, &mut ps, &mut list, &login_scope,
                                                            )
                                                            .await;
                                                        }
                                                        sync_mute_snapshot_for_session(
                                                            &s,
                                                            &mut list,
                                                            &gui_tx_clone,
                                                        )
                                                        .await;
                                                        if let Ok(pinned_resp) = crate::chat::get_pinned(&s).await {
                                                            if let Some(pids) = crate::chat::parse_pinned_conversations_checked(&pinned_resp) {
                                                                crate::chat::apply_pinned_threads(&mut list, &pids);
                                                                if session_matches_activation(&s, &uin, login_epoch) {
                                                                    let _ = gui_tx_clone.send(GuiEvent::PinnedSnapshotSynced {
                                                                        account: uin.clone(),
                                                                        epoch: login_epoch,
                                                                        pinned_ids: pids,
                                                                    });
                                                                }
                                                            }
                                                        }
                                                        spawn_archived_chat_sync_for_session(
                                                            &s,
                                                            &gui_tx_clone,
                                                            &ctx_clone,
                                                        );
                                                        let sync_snapshot = list.clone();
                                                        if session_matches_activation(&s, &uin, login_epoch) {
                                                            let _ = gui_tx_clone
                                                                .send(GuiEvent::ThreadsUpdated {
                                                                    account: uin.clone(),
                                                                    epoch: login_epoch,
                                                                    threads: list,
                                                                });
                                                            ctx_clone.request_repaint();

                                                            // Automatically sync Cloud/Group messages upon login without spamming phone prompt (#73)
                                                            if let Some(wtx) = WORKER_TX.get() {
                                                                let _ = wtx.send(
                                                                    WorkerCmd::SyncPhoneMessages {
                                                                        threads: sync_snapshot,
                                                                        send_phone_prompt: false,
                                                                    },
                                                                );
                                                            }
                                                        }

                                                        let s_kw = s.clone();
                                                        let tx_kw = gui_tx_clone.clone();
                                                        let ctx_kw = ctx_clone.clone();
                                                        tokio::spawn(async move {
                                                            if let Ok(kws) = crate::chat::fetch_sticker_suggest_keywords(&s_kw).await {
                                                                if !kws.is_empty() {
                                                                    let _ = tx_kw.send(GuiEvent::StickerSuggestKeywordsLoaded(kws));
                                                                    ctx_kw.request_repaint();
                                                                }
                                                            }
                                                        });
                                                    }
                                                    Err(e) => {
                                                        let _ = gui_tx_clone.send(GuiEvent::QrFailed(
                                                            format!("Xác nhận đăng nhập QR thất bại: {e}"),
                                                        ));
                                                        ctx_clone.request_repaint();
                                                    }
                                                }
                                            }
                                            Err(e) => {
                                                let _ = gui_tx_clone.send(GuiEvent::QrFailed(
                                                    format!("Quét QR thất bại hoặc hết hạn: {e}"),
                                                ));
                                                ctx_clone.request_repaint();
                                            }
                                        }
                                    }
                                    Err(e) => {
                                        let err_str = e.to_string();
                                        if let Some(secs) = crate::qr::parse_rate_limit_wait_secs(&err_str) {
                                            set_qr_cooldown(secs);
                                        }
                                        let _ = gui_tx_clone
                                            .send(GuiEvent::QrFailed(err_str));
                                        ctx_clone.request_repaint();
                                    }
                                }
                            });
                            current_qr_task = Some(handle);
                        }
                        ref cmd @ (WorkerCmd::RefreshThreads | WorkerCmd::RefreshThreadsManual) => {
                            let manual = matches!(cmd, WorkerCmd::RefreshThreadsManual);
                            let req_epoch = crate::account_manager::account_epoch();
                            let refresh_scope = crate::scheduler::ScheduledDispatchScope::capture();
                            let session_clone = session.clone();
                            let poll_clone = poll_state.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let mut s = session_clone.lock().await.clone();
                                let expected_uin = s
                                    .login
                                    .as_ref()
                                    .map(|l| l.uin.clone())
                                    .unwrap_or_default();
                                if s.login.is_some()
                                    && session_matches_activation(&s, &expected_uin, req_epoch)
                                {
                                    let verdict = if s.is_expired_marked() {
                                        crate::session::SessionStatus::Expired
                                    } else {
                                        s.session_status().await
                                    };
                                    match verdict {
                                        crate::session::SessionStatus::Valid => {}
                                        crate::session::SessionStatus::Expired => {
                                            if QR_LOGIN_ACTIVE.load(std::sync::atomic::Ordering::SeqCst)
                                                || !session_matches_activation(&s, &expected_uin, req_epoch)
                                            {
                                                return;
                                            }
                                            {
                                                let mut sl = session_clone.lock().await;
                                                if !sl
                                                    .login
                                                    .as_ref()
                                                    .is_some_and(|l| l.uin == expected_uin)
                                                    || crate::account_manager::account_epoch()
                                                        != req_epoch
                                                {
                                                    return;
                                                }
                                                sl.mark_expired();
                                                let _ = sl.save_to_file("session.json");
                                                sl.logout();
                                            }
                                            if crate::account_manager::account_epoch() == req_epoch
                                                && !QR_LOGIN_ACTIVE.swap(true, std::sync::atomic::Ordering::SeqCst)
                                            {
                                                let _ = gui_tx_clone.send(GuiEvent::SessionExpired(
                                                    "Phiên đăng nhập (zpw_sek) đã hết hạn trên máy chủ Zalo"
                                                        .into(),
                                                ));
                                                ctx_clone.request_repaint();
                                                if let Some(tx) = WORKER_TX.get() {
                                                    let _ = tx.send(WorkerCmd::RequestQr);
                                                }
                                            }
                                            return;
                                        }
                                        crate::session::SessionStatus::Unreachable => {
                                            if !session_matches_activation(&s, &expected_uin, req_epoch) {
                                                return;
                                            }
                                            crate::logger::log_error(
                                                "gui::refresh_threads",
                                                "không kết nối được máy chủ Zalo",
                                            );
                                            let _ = gui_tx_clone.send(GuiEvent::SessionUnreachable(
                                                "Không kết nối được máy chủ Zalo".into(),
                                            ));
                                            ctx_clone.request_repaint();
                                            return;
                                        }
                                    }
                                    if !session_matches_activation(&s, &expected_uin, req_epoch) {
                                        return;
                                    }
                                    flush_seen_outbox(session_clone.clone(), expected_uin.clone())
                                        .await;
                                    if let Some((uid, name)) = s.sync_profile_me().await {
                                        if crate::account_manager::account_epoch() != req_epoch
                                            || !session_matches_active(&s)
                                        {
                                            return;
                                        }
                                        let synced = s.login.clone().unwrap_or_default();
                                        {
                                            let mut sl = session_clone.lock().await;
                                            if !sl.login.as_ref().is_some_and(|l| {
                                                l.uin == expected_uin || l.uin == uid
                                            }) || crate::account_manager::account_epoch()
                                                != req_epoch
                                            {
                                                return;
                                            }
                                            if let Some(ref mut li) = sl.login {
                                                li.uin = uid.clone();
                                                if !name.is_empty() {
                                                    li.display_name = name.clone();
                                                }
                                                if !synced.avatar.is_empty() {
                                                    li.avatar = synced.avatar.clone();
                                                }
                                                if !synced.phone.is_empty() {
                                                    li.phone = synced.phone.clone();
                                                }
                                            }
                                            let _ = sl.save_to_file("session.json");
                                        }
                                        let name = if name.is_empty() {
                                            synced.display_name.clone()
                                        } else {
                                            name
                                        };
                                        let u_ava = s
                                            .login
                                            .as_ref()
                                            .map(|l| l.avatar.clone())
                                            .filter(|a| !a.is_empty());
                                        let _ = gui_tx_clone.send(GuiEvent::LoginSuccess {
                                            name,
                                            uin: uid,
                                            avatar: u_ava,
                                        });
                                    }
                                    let refresh_uin = s
                                        .login
                                        .as_ref()
                                        .map(|l| l.uin.as_str())
                                        .unwrap_or_default()
                                        .to_string();
                                    if !session_matches_activation(&s, &refresh_uin, req_epoch) {
                                        return;
                                    }
                                    let _ = gui_tx_clone.send(GuiEvent::StatusUpdate(
                                        "⏳ Đang làm mới danh bạ & nhóm từ máy chủ Zalo (1/3)…".into(),
                                    ));
                                    ctx_clone.request_repaint();
                                    let mut list = crate::chat::load_threads_cache_for(&refresh_uin);
                                    for thread in &mut list {
                                        thread.messages = Vec::new();
                                    }
                                    let mut positions = ThreadPositions::from_list(&list);
                                    let mut errors = Vec::new();
                                    match crate::chat::get_friends(&s).await {
                                        Ok(friends) => {
                                            let friend_ids: std::collections::HashSet<String> = friends
                                                .iter()
                                                .filter(|ft| ft.presentation.is_friend == Some(true))
                                                .map(|ft| ft.id.clone())
                                                .collect();
                                            for ft in friends {
                                                if let Some(idx) = positions.get(&ft.id) {
                                                    let ex = &mut list[idx];
                                                    crate::chat::adopt_thread_name(
                                                        ex,
                                                        ft.name,
                                                        ft.presentation.contact_name,
                                                    );
                                                    if crate::chat::should_replace_avatar(
                                                        ex.avatar.as_deref(),
                                                        ft.avatar.as_deref(),
                                                    ) {
                                                        ex.avatar = ft.avatar;
                                                    }
                                                    ex.is_group = ex.is_group || ft.is_group;
                                                    if ft.presentation.is_friend.is_some() {
                                                        ex.presentation.is_friend = ft.presentation.is_friend;
                                                    }
                                                } else {
                                                    positions.push(&mut list, ft);
                                                }
                                            }
                                            if !friend_ids.is_empty() {
                                                let s2m = s.login.as_ref().map(|l| l.send2me_id.as_str()).unwrap_or_default();
                                                for t in &mut list {
                                                    if !t.is_group && !crate::chat::is_cloud_thread(t, s2m) && !crate::chat::is_oa_or_system_thread(t) {
                                                        t.presentation.is_friend = Some(friend_ids.contains(&t.id));
                                                    }
                                                }
                                                if session_matches_activation(&s, &refresh_uin, req_epoch) {
                                                    let _ = gui_tx_clone.send(GuiEvent::FriendsLoaded {
                                                        account: refresh_uin.clone(),
                                                        epoch: req_epoch,
                                                        ids: friend_ids,
                                                    });
                                                }
                                            }
                                        }
                                        Err(e) => {
                                            crate::logger::log_error("gui::refresh_friends", &e.to_string());
                                            errors.push(format!("Danh bạ: {e}"));
                                        }
                                    }
                                    let _ = gui_tx_clone.send(GuiEvent::StatusUpdate(
                                        "⏳ Đang tải danh sách nhóm Zalo (2/3)…".into(),
                                    ));
                                    ctx_clone.request_repaint();
                                    match crate::chat::get_groups(&s).await {
                                        Ok(groups) => {
                                            for gt in groups {
                                                if let Some(idx) = positions.get(&gt.id) {
                                                    let ex = &mut list[idx];
                                                    if !gt.name.is_empty() {
                                                        ex.name = gt.name;
                                                    }
                                                    if crate::chat::should_replace_avatar(
                                                        ex.avatar.as_deref(),
                                                        gt.avatar.as_deref(),
                                                    ) {
                                                        ex.avatar = gt.avatar;
                                                    }
                                                    ex.presentation.posting_restricted = gt.presentation.posting_restricted;
                                                    ex.is_group = true;
                                                } else {
                                                    positions.push(&mut list, gt);
                                                }
                                            }
                                        }
                                        Err(e) => {
                                            crate::logger::log_error("gui::refresh_groups", &e.to_string());
                                            errors.push(format!("Nhóm: {e}"));
                                        }
                                    }
                                    crate::chat::with_account_storage_lock(|| {
                                        let db_path = crate::store::db_path_for_account(&refresh_uin);
                                        if let Ok(mut store) = crate::store::MessageStore::open(&db_path) {
                                            if store.ensure_storage_owner(&refresh_uin).is_ok() {
                                                let _ = store.hydrate_thread_summaries(&mut list);
                                            }
                                        }
                                    });
                                    if !session_matches_activation(&s, &refresh_uin, req_epoch) {
                                        return;
                                    }
                                    let _ = gui_tx_clone.send(GuiEvent::StatusUpdate(
                                        format!("⏳ Đang làm mới tin nhắn cho {} hội thoại (3/3)…", list.len()),
                                    ));
                                    ctx_clone.request_repaint();
                                    let mut fresh_ps = crate::chat::PollState::default();
                                    if let Err(e) =
                                        crate::chat::poll_gui_messages_scoped(
                                            &s,
                                            &mut fresh_ps,
                                            &mut list,
                                            &refresh_scope,
                                        )
                                            .await
                                    {
                                        crate::logger::log_error("gui::refresh_poll", &e.to_string());
                                        errors.push(format!("Tin nhắn: {e}"));
                                    }
                                    if !session_matches_activation(&s, &refresh_uin, req_epoch)
                                        || !refresh_scope.is_current_data()
                                    {
                                        return;
                                    }
                                    {
                                        let mut ps = poll_clone.lock().await;
                                        *ps = fresh_ps;
                                    }
                                    sync_mute_snapshot_for_session(
                                        &s,
                                        &mut list,
                                        &gui_tx_clone,
                                    )
                                    .await;
                                    if let Ok(pinned_resp) = crate::chat::get_pinned(&s).await {
                                        if let Some(pids) = crate::chat::parse_pinned_conversations_checked(&pinned_resp) {
                                            crate::chat::apply_pinned_threads(&mut list, &pids);
                                            if session_matches_activation(&s, &refresh_uin, req_epoch) {
                                                let _ = gui_tx_clone.send(GuiEvent::PinnedSnapshotSynced {
                                                    account: refresh_uin.clone(),
                                                    epoch: req_epoch,
                                                    pinned_ids: pids,
                                                });
                                            }
                                        }
                                    }
                                    if session_matches_activation(&s, &refresh_uin, req_epoch) {
                                        spawn_archived_chat_sync_for_session(&s, &gui_tx_clone, &ctx_clone);
                                    }
                                    let total_msgs: usize =
                                        list.iter().map(|t| t.messages.len()).sum();
                                    let n_threads = list.len();
                                    if session_matches_activation(&s, &refresh_uin, req_epoch) {
                                        let _ = gui_tx_clone.send(GuiEvent::ThreadsUpdated {
                                            account: refresh_uin,
                                            epoch: req_epoch,
                                            threads: list,
                                        });
                                        let _ = gui_tx_clone.send(GuiEvent::RefreshFinished {
                                            threads: n_threads,
                                            messages: total_msgs,
                                            errors,
                                            manual,
                                        });
                                        ctx_clone.request_repaint();
                                    }
                                }
                            });
                        }
                        WorkerCmd::PollMessages {
                            account_uin,
                            epoch: poll_epoch,
                            known_threads,
                        } => {
                            let start_poll = match POLL_GATE.lock() {
                                Ok(mut gate) => gate.begin(),
                                Err(poisoned) => poisoned.into_inner().begin(),
                            };
                            if !start_poll {
                                continue;
                            }

                            let session_clone = session.clone();
                            let poll_clone = poll_state.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            let poll_scope = crate::scheduler::ScheduledDispatchScope::capture();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                if s.login.is_some()
                                    && session_matches_activation(&s, &account_uin, poll_epoch)
                                    && poll_scope.matches_session(&s)
                                {
                                    let mut temp_threads: Vec<Thread> = known_threads
                                        .into_iter()
                                        .map(|(id, name, is_group)| Thread {
                                            presentation: Default::default(),
                                            unread: Default::default(),
                                            id,
                                            name,
                                            preview: String::new(),
                                            time: String::new(),
                                            avatar: None,
                                            is_group,
                                            messages: Vec::new(),
                                            vanish: None,
                                        })
                                        .collect();

                                    let mut poll_err: Option<anyhow::Error> = None;
                                    for _ in 0..3 {
                                        if !session_matches_activation(&s, &account_uin, poll_epoch)
                                        {
                                            break;
                                        }
                                        let poll_res = {
                                            let mut ps = poll_clone.lock().await;
                                            crate::chat::get_chat_from_polling(&s, &mut ps).await
                                        };
                                        match poll_res {
                                            Ok(lp_resp) => {
                                                crate::chat::merge_previews_for_account(
                                                    &mut temp_threads,
                                                    &lp_resp,
                                                    Some(&account_uin),
                                                );
                                                let data_node =
                                                    lp_resp.get("data").unwrap_or(&lp_resp);
                                                let sync_evs =
                                                    crate::chat::extract_sync_control_events_v2(
                                                        data_node,
                                                    );
                                                if !sync_evs.is_empty() {
                                                    let s_sync = s.clone();
                                                    let gui_tx_sync = gui_tx_clone.clone();
                                                    let ctx_sync = ctx_clone.clone();
                                                    tokio::spawn(async move {
                                                        handle_mobile_sync_controls(
                                                            sync_evs,
                                                            s_sync,
                                                            gui_tx_sync,
                                                            ctx_sync,
                                                            false,
                                                        )
                                                        .await;
                                                    });
                                                }
                                                let more = data_node
                                                    .get("more")
                                                    .and_then(serde_json::Value::as_i64)
                                                    .unwrap_or(0);
                                                let has_reset = data_node
                                                    .get("resetLastActionId")
                                                    .and_then(serde_json::Value::as_str)
                                                    .map(|r| r != "0" && !r.is_empty())
                                                    .unwrap_or(false);
                                                if more == 0 && !has_reset {
                                                    break;
                                                }
                                            }
                                            Err(e) => {
                                                poll_err = Some(e);
                                                break;
                                            }
                                        }
                                    }

                                    if session_matches_active(&s)
                                        && crate::account_manager::account_epoch() == poll_epoch
                                    {
                                        flush_seen_outbox(
                                            session_clone.clone(),
                                            account_uin.clone(),
                                        )
                                        .await;
                                    }

                                    match poll_err {
                                        Some(e) => {
                                            if !session_matches_active(&s)
                                                || crate::account_manager::account_epoch()
                                                    != poll_epoch
                                                || !poll_scope.is_current_data()
                                            {
                                                finish_message_poll();
                                                return;
                                            }
                                            if crate::session::SessionStatus::from_error(&e)
                                                == crate::session::SessionStatus::Expired
                                            {
                                                if QR_LOGIN_ACTIVE.load(std::sync::atomic::Ordering::SeqCst)
                                                    || !session_matches_active(&s)
                                                {
                                                    finish_message_poll();
                                                    return;
                                                }
                                                let should_request_qr = {
                                                    let mut sl = session_clone.lock().await;
                                                    if sl.login.is_none() {
                                                        false
                                                    } else {
                                                        sl.mark_expired();
                                                        let _ = sl.save_to_file("session.json");
                                                        sl.logout();
                                                        true
                                                    }
                                                };
                                                if should_request_qr
                                                    && !QR_LOGIN_ACTIVE.swap(true, std::sync::atomic::Ordering::SeqCst)
                                                {
                                                    let _ = gui_tx_clone.send(GuiEvent::SessionExpired(
                                                        "Phiên đăng nhập (zpw_sek) đã hết hạn".into(),
                                                    ));
                                                    ctx_clone.request_repaint();
                                                    if let Some(tx) = WORKER_TX.get() {
                                                        let _ = tx.send(WorkerCmd::RequestQr);
                                                    }
                                                }
                                            } else {
                                                // The session is untouched: report and retry on
                                                // the next poll instead of logging the user out.
                                                crate::logger::log_error(
                                                    "gui::poll_messages",
                                                    &e.to_string(),
                                                );
                                                let _ = gui_tx_clone.send(
                                                    GuiEvent::SessionUnreachable(e.to_string()),
                                                );
                                                ctx_clone.request_repaint();
                                            }
                                        }
                                        None => {
                                            if !session_matches_activation(
                                                &s, &account_uin, poll_epoch,
                                            ) || !poll_scope.is_current_data()
                                            {
                                                finish_message_poll();
                                                return;
                                            }
                                            temp_threads.retain(|t| !t.messages.is_empty());
                                            if !temp_threads.is_empty() {
                                                let fingerprint = |ts: &[Thread]| -> u64 {
                                                    use std::hash::{Hash, Hasher};
                                                    let mut h = std::collections::hash_map::DefaultHasher::new();
                                                    for th in ts {
                                                        th.id.hash(&mut h);
                                                        th.preview.hash(&mut h);
                                                        th.messages.len().hash(&mut h);
                                                        th.messages
                                                            .last()
                                                            .map(|m| m.id.clone())
                                                            .unwrap_or_default()
                                                            .hash(&mut h);
                                                        th.unread.last_seen_id.hash(&mut h);
                                                        th.unread.unread_ids.len().hash(&mut h);
                                                        th.unread.marked_unread.hash(&mut h);
                                                        for m in &th.messages {
                                                            if let Some(ref loc) = m.location {
                                                                m.id.hash(&mut h);
                                                                loc.lat.to_bits().hash(&mut h);
                                                                loc.lon.to_bits().hash(&mut h);
                                                                loc.label.hash(&mut h);
                                                                loc.address.hash(&mut h);
                                                                loc.map_url.hash(&mut h);
                                                                loc.is_live.hash(&mut h);
                                                            }
                                                        }
                                                    }
                                                    h.finish()
                                                };
                                                static LAST_SENT: std::sync::Mutex<(u64, u64)> =
                                                    std::sync::Mutex::new((0, 0));
                                                let fp = fingerprint(&temp_threads);
                                                let is_fresh = match LAST_SENT.lock() {
                                                    Ok(mut g) => {
                                                        if *g == (poll_epoch, fp) {
                                                            false
                                                        } else {
                                                            *g = (poll_epoch, fp);
                                                            true
                                                        }
                                                    }
                                                    Err(_) => true,
                                                };
                                                if is_fresh
                                                    && session_matches_activation(
                                                        &s, &account_uin, poll_epoch,
                                                    )
                                                {
                                                    let _ = gui_tx_clone.send(
                                                        GuiEvent::LiveThreadsUpdated {
                                                            account: account_uin.clone(),
                                                            epoch: poll_epoch,
                                                            threads: temp_threads.clone(),
                                                        },
                                                    );
                                                    ctx_clone.request_repaint();
                                                }
                                                let needs_resolve = temp_threads.iter().any(|t| {
                                                    !t.presentation.contact_name
                                                        && (t.name.is_empty()
                                                            || crate::chat::is_placeholder_thread_name(&t.name, &t.id)
                                                            || crate::chat::is_generic_thread_name(&t.name))
                                                });
                                                if needs_resolve {
                                                    crate::chat::resolve_thread_names(
                                                        &s,
                                                        &mut temp_threads,
                                                    )
                                                    .await;
                                                    if !poll_scope.is_current_data() {
                                                        finish_message_poll();
                                                        return;
                                                    }
                                                    if session_matches_activation(
                                                        &s, &account_uin, poll_epoch,
                                                    ) {
                                                        let _ = gui_tx_clone.send(
                                                            GuiEvent::ThreadsUpdated {
                                                                account: account_uin.clone(),
                                                                epoch: poll_epoch,
                                                                threads: temp_threads.clone(),
                                                            },
                                                        );
                                                        ctx_clone.request_repaint();
                                                    }
                                                }
                                                let rules = crate::api_mcp::load_autoreply_rules();
                                                if rules.iter().any(|r| r.enabled) {
                                                    for t in &temp_threads {
                                                        for m in &t.messages {
                                                            if !m.is_outgoing {
                                                                if let Some(matched) = crate::api_mcp::match_autoreply_rule(&rules, &m.text, t.is_group) {
                                                                    let reply_text = matched.reply_text;
                                                                    let client_id = crate::chat::next_client_message_id();
                                                                    let res = if t.is_group {
                                                                        crate::chat::send_group_message_with_client_id(&s, &t.id, &reply_text, client_id).await
                                                                    } else {
                                                                        crate::chat::send_message_with_client_id(&s, &t.id, &reply_text, client_id).await
                                                                    };
                                                                    if let Ok(resp) = res {
                                                                        if resp_error_code(&resp).is_none() {
                                                                            let msg_id = extract_msg_id(&resp);
                                                                            let _ = gui_tx_clone.send(GuiEvent::MessageSent {
                                                                                client_message_id: client_id.to_string(),
                                                                                thread_id: t.id.clone(),
                                                                                text: reply_text,
                                                                                msg_id,
                                                                            });
                                                                        }
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                finish_message_poll();
                            });
                        }
                        WorkerCmd::SyncHistory { threads } => {
                            use std::sync::atomic::Ordering;
                            if crate::history_sync::RUNNING.swap(true, Ordering::SeqCst) {
                                continue;
                            }
                            crate::history_sync::CANCEL.store(false, Ordering::Relaxed);
                            let sync_epoch = crate::account_manager::account_epoch();
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                let uin = s
                                    .login
                                    .as_ref()
                                    .map(|l| l.uin.as_str())
                                    .unwrap_or_default()
                                    .to_string();
                                if !session_matches_activation(&s, &uin, sync_epoch) {
                                    crate::history_sync::RUNNING.store(false, Ordering::SeqCst);
                                    return;
                                }
                                let total = threads.len();
                                let mut added = 0;
                                let mut errors = Vec::new();
                                let mut synced_threads = Vec::with_capacity(total);
                                for (i, (id, name, is_group)) in threads.into_iter().enumerate() {
                                    if crate::history_sync::CANCEL.load(Ordering::Relaxed) {
                                        break;
                                    }
                                    let _ = gui_tx_clone.send(GuiEvent::StatusUpdate(format!(
                                        "Đang đồng bộ {}/{total} · {name}",
                                        i + 1
                                    )));
                                    ctx_clone.request_repaint();
                                    let mut t = Thread {
                                        id,
                                        name,
                                        preview: String::new(),
                                        time: String::new(),
                                        avatar: None,
                                        is_group,
                                        messages: Vec::new(),
                                        ..Default::default()
                                    };
                                    match crate::history_sync::sync_thread(&s, &mut t).await {
                                        Ok(n) => {
                                            added += n;
                                            if !t.messages.is_empty() {
                                                synced_threads.push(t);
                                            }
                                        }
                                        Err(e) => errors.push(format!("{}: {e}", t.name)),
                                    }
                                }
                                let uin_cache = uin.clone();
                                if let Ok(updated_threads) = tokio::task::spawn_blocking(move || {
                                    crate::chat::with_account_storage_lock(|| {
                                        let mut updated_threads =
                                            load_hydrated_threads_for_account(
                                                &uin_cache,
                                                crate::store::MessageStore::PRELOAD_MSGS,
                                            );
                                        let mut positions =
                                            ThreadPositions::from_list(&updated_threads);
                                        for synced in synced_threads {
                                            if let Some(idx) = positions.get(&synced.id) {
                                                crate::chat::merge_thread_into(
                                                    &mut updated_threads[idx],
                                                    synced,
                                                    false,
                                                );
                                            } else {
                                                positions.push(&mut updated_threads, synced);
                                            }
                                        }
                                        crate::chat::save_threads_cache_for(&uin_cache, &updated_threads);
                                        updated_threads
                                    })
                                })
                                .await
                                {
                                    if session_matches_activation(&s, &uin, sync_epoch) {
                                        let _ = gui_tx_clone.send(GuiEvent::ThreadsUpdated {
                                            account: uin.clone(),
                                            epoch: sync_epoch,
                                            threads: updated_threads,
                                        });
                                    }
                                }
                                if session_matches_activation(&s, &uin, sync_epoch) {
                                    let _ = gui_tx_clone.send(GuiEvent::SyncFinished {
                                        added,
                                        errors,
                                        cancelled: crate::history_sync::CANCEL.load(Ordering::Relaxed),
                                    });
                                    ctx_clone.request_repaint();
                                }
                                crate::history_sync::RUNNING.store(false, Ordering::SeqCst);
                            });
                        }
                        WorkerCmd::LoadMediaPage {
                            request_id,
                            thread_id,
                            has,
                            before,
                            limit,
                        } => {
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            let session_clone = session.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                let uin = s
                                    .login
                                    .as_ref()
                                    .map(|l| l.uin.clone())
                                    .unwrap_or_default();
                                let epoch = crate::account_manager::account_epoch();
                                let db_path = crate::store::db_path_for_account(&uin);
                                if uin.is_empty()
                                    || !std::path::Path::new(&db_path).exists()
                                {
                                    let _ = gui_tx_clone.send(GuiEvent::MediaPageLoaded {
                                        request_id,
                                        rows: Vec::new(),
                                        has_more: false,
                                        error: None,
                                    });
                                    ctx_clone.request_repaint();
                                    return;
                                }
                                let outcome = tokio::task::spawn_blocking(
                                    move || -> anyhow::Result<(
                                        Vec<crate::store::StoredMessage>,
                                        bool,
                                    )> {
                                        let store =
                                            crate::store::MessageStore::open_no_migrate(&db_path)?;
                                        let query = crate::store::SearchQuery {
                                            in_thread: Some(thread_id),
                                            has: vec![has],
                                            before_row: before,
                                            ..Default::default()
                                        };
                                        let mut rows = store.search_messages_advanced(
                                            &query,
                                            limit.saturating_add(1),
                                        )?;
                                        let has_more = rows.len() > limit;
                                        rows.truncate(limit);
                                        Ok((rows, has_more))
                                    },
                                )
                                .await;
                                if !session_matches_activation(&s, &uin, epoch) {
                                    return;
                                }
                                let (rows, has_more, error) = match outcome {
                                    Ok(Ok((rows, has_more))) => (rows, has_more, None),
                                    Ok(Err(e)) => (Vec::new(), true, Some(e.to_string())),
                                    Err(e) => (Vec::new(), true, Some(e.to_string())),
                                };
                                let _ = gui_tx_clone.send(GuiEvent::MediaPageLoaded {
                                    request_id,
                                    rows,
                                    has_more,
                                    error,
                                });
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::LoadLocalHistory(request) => {
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            let wipe_gen_clone = std::sync::Arc::clone(&history_wipe_gen);
                            let admission_wipe_gen =
                                wipe_gen_clone.load(std::sync::atomic::Ordering::SeqCst);
                            let wipe_gate_clone = std::sync::Arc::clone(&history_wipe_gate);
                            tokio::spawn(async move {
                                let req_clone = request.clone();
                                let wipe_gen_inner = std::sync::Arc::clone(&wipe_gen_clone);
                                enum LocalPageOutcome {
                                    Loaded(Option<Thread>),
                                    Stale,
                                }
                                let outcome = tokio::task::spawn_blocking(move || {
                                    let _wipe_guard = wipe_gate_clone
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner());
                                    if wipe_gen_inner.load(std::sync::atomic::Ordering::SeqCst)
                                        != admission_wipe_gen
                                        || crate::account_manager::account_epoch()
                                            != req_clone.epoch()
                                    {
                                        return LocalPageOutcome::Stale;
                                    }
                                    let db_path =
                                        crate::store::db_path_for_account(req_clone.account());
                                    let loaded = crate::store::MessageStore::open(&db_path)
                                        .ok()
                                        .and_then(|store| {
                                            let mut thread = Thread {
                                                id: req_clone.thread_id().to_string(),
                                                ..Default::default()
                                            };
                                            store
                                                .hydrate_thread_page(
                                                    &mut thread,
                                                    crate::store::MessageStore::PRELOAD_MSGS,
                                                )
                                                .ok()?;
                                            // Failed sends live only in the outbox: show
                                            // them again when the thread is opened.
                                            append_failed_send_bubbles(&store, &mut thread);
                                            Some(thread)
                                        });
                                    LocalPageOutcome::Loaded(loaded)
                                })
                                .await;
                                let Ok(LocalPageOutcome::Loaded(thread)) = outcome else {
                                    if let Err(_) = outcome {
                                        let _ = gui_tx_clone.send(GuiEvent::LocalHistoryLoaded {
                                            request,
                                            thread: None,
                                        });
                                        ctx_clone.request_repaint();
                                    }
                                    return;
                                };
                                if wipe_gen_clone.load(std::sync::atomic::Ordering::SeqCst)
                                    != admission_wipe_gen
                                    || crate::account_manager::account_epoch() != request.epoch()
                                {
                                    return;
                                }
                                let _ = gui_tx_clone.send(GuiEvent::LocalHistoryLoaded {
                                    request,
                                    thread,
                                });
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::SearchThreadMessages {
                            thread_id,
                            query,
                            request_id,
                        } => {
                            let ctx_clone = egui_ctx.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let wipe_gen_clone = std::sync::Arc::clone(&history_wipe_gen);
                            let admission_wipe_gen =
                                wipe_gen_clone.load(std::sync::atomic::Ordering::SeqCst);
                            let wipe_gate_clone = std::sync::Arc::clone(&history_wipe_gate);
                            let account_uin = crate::account_manager::active_uin();
                            let epoch = crate::account_manager::account_epoch();
                            tokio::spawn(async move {
                                let wipe_gen_inner = std::sync::Arc::clone(&wipe_gen_clone);
                                // One extra row past the cap detects truncation.
                                let fetch_limit =
                                    crate::store::MessageStore::THREAD_SEARCH_MAX_MATCHES + 1;
                                let thread_id_q = thread_id.clone();
                                let query_q = query.clone();
                                enum SearchOutcome {
                                    Found(Vec<String>),
                                    Failed(String),
                                    Stale,
                                }
                                let outcome = tokio::task::spawn_blocking(move || {
                                    let _wipe_guard = wipe_gate_clone
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner());
                                    if wipe_gen_inner.load(std::sync::atomic::Ordering::SeqCst)
                                        != admission_wipe_gen
                                        || crate::account_manager::account_epoch() != epoch
                                    {
                                        return SearchOutcome::Stale;
                                    }
                                    let db_path = crate::store::db_path_for_account(&account_uin);
                                    match crate::store::MessageStore::open(&db_path) {
                                        Ok(store) => match store.search_thread_message_ids(
                                            &thread_id_q,
                                            &query_q,
                                            fetch_limit,
                                        ) {
                                            Ok(ids) => SearchOutcome::Found(ids),
                                            Err(err) => SearchOutcome::Failed(err.to_string()),
                                        },
                                        Err(err) => SearchOutcome::Failed(err.to_string()),
                                    }
                                })
                                .await;
                                let (mut match_ids, error) = match outcome {
                                    Ok(SearchOutcome::Found(ids)) => (ids, None),
                                    Ok(SearchOutcome::Failed(message)) => {
                                        (Vec::new(), Some(message))
                                    }
                                    // Stale epoch/wipe or a dropped blocking task:
                                    // the UI token guard discards the reply.
                                    _ => return,
                                };
                                let truncated = match_ids.len()
                                    > crate::store::MessageStore::THREAD_SEARCH_MAX_MATCHES;
                                if truncated {
                                    match_ids.truncate(
                                        crate::store::MessageStore::THREAD_SEARCH_MAX_MATCHES,
                                    );
                                }
                                if wipe_gen_clone.load(std::sync::atomic::Ordering::SeqCst)
                                    != admission_wipe_gen
                                    || crate::account_manager::account_epoch() != epoch
                                {
                                    return;
                                }
                                let _ = gui_tx_clone.send(GuiEvent::ThreadSearchResults {
                                    thread_id,
                                    query,
                                    request_id,
                                    match_ids,
                                    truncated,
                                    error,
                                });
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::LoadGroupHistory {
                            group_id,
                            is_group,
                            have,
                            user_initiated,
                        } => {
                            let admission_scope =
                                crate::scheduler::ScheduledDispatchScope::capture();
                            let poll_epoch = crate::account_manager::account_epoch();
                            let admission_wipe_gen =
                                history_wipe_gen.load(std::sync::atomic::Ordering::SeqCst);
                            let inflight_key =
                                (poll_epoch, admission_wipe_gen, group_id.clone());
                            let initial_req = HistoryLoadRequest {
                                is_group,
                                have,
                                user_initiated,
                            };
                            let owner_id = history_load_seq
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            {
                                let mut map = history_load_inflight
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                if let Some(entry) = map.get_mut(&inflight_key) {
                                    if user_initiated {
                                        entry.followup_explicit = Some(initial_req);
                                    } else {
                                        entry.followup_refresh = Some(initial_req);
                                    }
                                    continue;
                                }
                                map.insert(
                                    inflight_key.clone(),
                                    HistoryLoadInflightEntry {
                                        owner_id,
                                        followup_explicit: None,
                                        followup_refresh: None,
                                    },
                                );
                            }
                            struct HistoryLoadInflightGuard {
                                map: std::sync::Arc<
                                    std::sync::Mutex<
                                        std::collections::HashMap<
                                            (u64, u64, String),
                                            HistoryLoadInflightEntry,
                                        >,
                                    >,
                                >,
                                key: (u64, u64, String),
                                owner_id: u64,
                            }
                            impl Drop for HistoryLoadInflightGuard {
                                fn drop(&mut self) {
                                    let mut map = self
                                        .map
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner());
                                    if map
                                        .get(&self.key)
                                        .is_some_and(|entry| entry.owner_id == self.owner_id)
                                    {
                                        map.remove(&self.key);
                                    }
                                }
                            }
                            let inflight_guard = HistoryLoadInflightGuard {
                                map: std::sync::Arc::clone(&history_load_inflight),
                                key: inflight_key.clone(),
                                owner_id,
                            };
                            let inflight_map_clone = std::sync::Arc::clone(&history_load_inflight);
                            let db_window_map_clone = std::sync::Arc::clone(&history_db_min_window);
                            let cloud_resume_map_clone =
                                std::sync::Arc::clone(&history_cloud_resume);
                            let pending_persist_map_clone =
                                std::sync::Arc::clone(&history_pending_persist);
                            let wipe_gen_clone = std::sync::Arc::clone(&history_wipe_gen);
                            let wipe_gate_clone = std::sync::Arc::clone(&history_wipe_gate);
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let _inflight_guard = inflight_guard;
                                let mut current_req = initial_req;
                                let mut delivered_count = current_req.have;
                                loop {
                                    let mut performed_open_refresh = false;
                                    let s = session_clone.lock().await.clone();
                                    let account_still_active = s.login.is_some()
                                        && session_matches_active(&s)
                                        && admission_scope.matches_session(&s)
                                        && crate::account_manager::account_epoch() == poll_epoch
                                        && wipe_gen_clone.load(std::sync::atomic::Ordering::SeqCst)
                                            == admission_wipe_gen;
                                    if account_still_active {
                                        let is_send2me = s
                                            .login
                                            .as_ref()
                                            .map(|l| {
                                                !l.send2me_id.is_empty()
                                                    && l.send2me_id == group_id
                                            })
                                            .unwrap_or(false);
                                        let uin = s
                                            .login
                                            .as_ref()
                                            .map(|l| l.uin.clone())
                                            .unwrap_or_default();
                                        let db_path = crate::store::db_path_for_account(&uin);
                                        let min_window = db_window_map_clone
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner())
                                            .get(&inflight_key)
                                            .copied()
                                            .unwrap_or(0);
                                        let load_limit =
                                            crate::history_sync::compute_local_db_window(
                                                current_req.have,
                                                min_window,
                                            );
                                        let gid_db = group_id.clone();
                                        let db_path_read = db_path.clone();
                                        let req_is_group = current_req.is_group;
                                        let db_join = tokio::task::spawn_blocking(move || {
                                            let mut thread = Thread {
                                                presentation: Default::default(),
                                                unread: Default::default(),
                                                id: gid_db.clone(),
                                                name: String::new(),
                                                preview: String::new(),
                                                time: String::new(),
                                                avatar: None,
                                                is_group: req_is_group && !is_send2me,
                                                messages: Vec::new(),
                                                vanish: None,
                                            };
                                            let store =
                                                crate::store::MessageStore::open(&db_path_read)
                                                    .map_err(|e| e.to_string())?;
                                            let raw_rows = store
                                                .hydrate_single_thread(&mut thread, load_limit)
                                                .map_err(|e| e.to_string())?;
                                            let oldest = store.oldest_msg_id(&gid_db);
                                            Ok::<(Thread, usize, Option<String>), String>((
                                                thread, raw_rows, oldest,
                                            ))
                                        })
                                        .await;

                                        let mut join_failed = false;
                                        let (mut t, raw_db_rows, db_oldest, db_read_ok, local_db_err) =
                                            match db_join {
                                                Ok(Ok((thread, raw_rows, oldest))) => {
                                                    (thread, raw_rows, oldest, true, None)
                                                }
                                                Ok(Err(db_err)) => (
                                                    Thread {
                                                        id: group_id.clone(),
                                                        is_group: current_req.is_group
                                                            && !is_send2me,
                                                        ..Default::default()
                                                    },
                                                    0,
                                                    None,
                                                    false,
                                                    Some(db_err),
                                                ),
                                                Err(je) => {
                                                    join_failed = true;
                                                    let _wipe_lock = wipe_gate_clone
                                                        .lock()
                                                        .unwrap_or_else(|e| e.into_inner());
                                                    if session_matches_active(&s)
                                                        && crate::account_manager::account_epoch()
                                                            == poll_epoch
                                                        && wipe_gen_clone.load(
                                                            std::sync::atomic::Ordering::SeqCst,
                                                        ) == admission_wipe_gen
                                                    {
                                                        if current_req.user_initiated {
                                                            let _ = gui_tx_clone.send(
                                                                GuiEvent::HistoryStatusUpdate {
                                                                    text: format!(
                                                                        "⚠️ Không thể đọc lịch sử trên máy ({je}) — bấm lại để thử lại"
                                                                    ),
                                                                    account_uin: uin.clone(),
                                                                },
                                                            );
                                                        }
                                                        let _ = gui_tx_clone.send(
                                                            GuiEvent::HistoryLoadFinished {
                                                                thread_id: group_id.clone(),
                                                                account_uin: uin.clone(),
                                                                completed: false,
                                                            },
                                                        );
                                                        ctx_clone.request_repaint();
                                                    }
                                                    (
                                                        Thread::default(),
                                                        0,
                                                        None,
                                                        false,
                                                        Some(je.to_string()),
                                                    )
                                                }
                                            };

                                        if !join_failed {
                                            let pending_unsaved = pending_persist_map_clone
                                                .lock()
                                                .unwrap_or_else(|e| e.into_inner())
                                                .get(&inflight_key)
                                                .cloned();
                                            let has_pending_unsaved = pending_unsaved.is_some();
                                            if let Some(pending_t) = pending_unsaved {
                                                crate::chat::merge_thread_into(
                                                    &mut t, pending_t, false,
                                                );
                                            }
                                            let loaded_from_db = t.messages.len();
                                            let persisted_fp = |msgs: &[crate::chat::ChatMessage]| -> Vec<(String, String, String, String, String, i64, bool, String)> {
                                                msgs.iter()
                                                    .map(|m| {
                                                        let sm = crate::store::StoredMessage::from(m);
                                                        (
                                                            sm.msg_id,
                                                            sm.sender_id,
                                                            sm.sender_name,
                                                            sm.text,
                                                            sm.msg_type,
                                                            sm.ts,
                                                            sm.is_outgoing,
                                                            sm.raw_json,
                                                        )
                                                    })
                                                    .collect()
                                            };
                                            let before_remote_fp = persisted_fp(&t.messages);
                                            let mut api_error: Option<String> = None;
                                            let mut server_exhausted = false;
                                            let mut hit_page_cap_with_more = false;
                                            let mut ran_older_walk = false;
                                            let mut older_walk_changed = false;
                                            let mut pending_resume_checkpoint: Option<(String, bool)> =
                                                None;
                                            let is_cloud_backed =
                                                current_req.is_group || is_send2me;

                                            let cloud_open_refresh =
                                                is_cloud_backed && !current_req.user_initiated;
                                            if !is_cloud_backed
                                                && !current_req.user_initiated
                                                && db_read_ok
                                            {
                                                performed_open_refresh = true;
                                            }

                                            if loaded_from_db <= current_req.have
                                                || cloud_open_refresh
                                            {
                                                if !is_cloud_backed
                                                    && current_req.user_initiated
                                                    && loaded_from_db <= current_req.have
                                                {
                                                    let mut one_list = vec![t.clone()];
                                                    let mut any_ok = false;
                                                    let mut last_err: Option<String> = None;
                                                    match crate::chat::get_last_msgs(
                                                        &s,
                                                        std::slice::from_ref(&group_id),
                                                    )
                                                    .await
                                                    {
                                                        Ok(resp) => {
                                                            any_ok = true;
                                                            crate::chat::merge_previews_for_account(
                                                                &mut one_list,
                                                                &resp,
                                                                Some(&uin),
                                                            );
                                                        }
                                                        Err(e) => {
                                                            last_err = Some(e.to_string());
                                                        }
                                                    }
                                                    match crate::chat::get_last_msgs(&s, &[]).await
                                                    {
                                                        Ok(resp_all) => {
                                                            any_ok = true;
                                                            crate::chat::merge_previews_for_account(
                                                                &mut one_list,
                                                                &resp_all,
                                                                Some(&uin),
                                                            );
                                                        }
                                                        Err(e) => {
                                                            if last_err.is_none() {
                                                                last_err = Some(e.to_string());
                                                            }
                                                        }
                                                    }
                                                    if !any_ok {
                                                        api_error = last_err;
                                                    }
                                                    if let Some(updated) = one_list
                                                        .into_iter()
                                                        .find(|x| x.id == group_id)
                                                    {
                                                        t = updated;
                                                    }
                                                }
                                                if is_cloud_backed {
                                                    const MAX_CLOUD_PAGES: usize = 10;
                                                    let mut remaining_pages = MAX_CLOUD_PAGES;
                                                    let saved_resume = if wipe_gen_clone
                                                        .load(std::sync::atomic::Ordering::SeqCst)
                                                        == admission_wipe_gen
                                                    {
                                                        cloud_resume_map_clone
                                                            .lock()
                                                            .unwrap_or_else(|e| e.into_inner())
                                                            .get(&inflight_key)
                                                            .cloned()
                                                    } else {
                                                        None
                                                    };
                                                    let (mut cursor_id, mut is_old) =
                                                        if let Some((sc, sio)) = saved_resume {
                                                            (Some(sc), sio)
                                                        } else {
                                                            let cid = crate::history_sync::oldest_server_msg_id(
                                                                &t.messages,
                                                            )
                                                            .or_else(|| {
                                                                db_oldest.filter(|id| {
                                                                    crate::history_sync::is_server_msg_id(id)
                                                                })
                                                            });
                                                            (cid, false)
                                                        };
                                                    let had_local_cursor = cursor_id.is_some();
                                                    let mut can_walk_back = had_local_cursor
                                                        && loaded_from_db <= current_req.have;

                                                    if cursor_id.is_none() || cloud_open_refresh {
                                                        remaining_pages =
                                                            remaining_pages.saturating_sub(1);
                                                        match crate::chat::get_cloud_messages(
                                                            &s,
                                                            &group_id,
                                                            "9223372036854775808",
                                                            false,
                                                            50,
                                                        )
                                                        .await
                                                        {
                                                            Ok(cm_resp) => {
                                                                performed_open_refresh = true;
                                                                crate::chat::merge_group_history(
                                                                    &mut t, &cm_resp,
                                                                );
                                                                let (
                                                                    has_more,
                                                                    next_is_old,
                                                                    server_cursor,
                                                                ) = crate::chat::parse_cloud_page_meta(
                                                                    &cm_resp,
                                                                );
                                                                if !had_local_cursor {
                                                                    is_old = next_is_old;
                                                                    cursor_id =
                                                                        crate::history_sync::oldest_server_msg_id(
                                                                            &t.messages,
                                                                        )
                                                                        .or_else(|| {
                                                                            server_cursor.filter(|id| {
                                                                                crate::history_sync::is_server_msg_id(id)
                                                                            })
                                                                        });
                                                                    can_walk_back = has_more
                                                                        && cursor_id.is_some();
                                                                    if !has_more {
                                                                        server_exhausted = true;
                                                                    } else if cursor_id.is_none() {
                                                                        api_error = Some(
                                                                            "Con trỏ phân trang từ máy chủ không hợp lệ"
                                                                                .into(),
                                                                        );
                                                                    }
                                                                } else if !has_more
                                                                    && loaded_from_db == 0
                                                                {
                                                                    server_exhausted = true;
                                                                    can_walk_back = false;
                                                                } else if t.messages.len()
                                                                    > current_req.have
                                                                {
                                                                    can_walk_back = false;
                                                                }
                                                            }
                                                            Err(e)
                                                                if crate::chat::is_cloud_stop_retry(
                                                                    &e,
                                                                ) =>
                                                            {
                                                                performed_open_refresh = true;
                                                                if !had_local_cursor {
                                                                    server_exhausted = true;
                                                                }
                                                                can_walk_back = false;
                                                            }
                                                            Err(e) => {
                                                                api_error = Some(e.to_string());
                                                                can_walk_back = false;
                                                            }
                                                        }
                                                    }

                                                    if api_error.is_none()
                                                        && can_walk_back
                                                        && remaining_pages > 0
                                                    {
                                                        ran_older_walk = true;
                                                        let before_walk_fp =
                                                            persisted_fp(&t.messages);
                                                        let page_offset =
                                                            MAX_CLOUD_PAGES - remaining_pages;
                                                        let mut cursor = cursor_id.unwrap_or_else(
                                                            || "9223372036854775808".into(),
                                                        );
                                                        let mut walked_to_more = false;
                                                        for page in 1..=remaining_pages {
                                                            if !session_matches_active(&s)
                                                                || crate::account_manager::account_epoch()
                                                                    != poll_epoch
                                                                || !admission_scope.is_current_data()
                                                                || wipe_gen_clone.load(
                                                                    std::sync::atomic::Ordering::SeqCst,
                                                                ) != admission_wipe_gen
                                                            {
                                                                walked_to_more = false;
                                                                break;
                                                            }
                                                            let prev_len = t.messages.len();
                                                            let cm_old =
                                                                match crate::chat::get_cloud_messages(
                                                                    &s,
                                                                    &group_id,
                                                                    &cursor,
                                                                    is_old,
                                                                    50,
                                                                )
                                                                .await
                                                                {
                                                                    Ok(resp) => resp,
                                                                    Err(e)
                                                                        if crate::chat::is_cloud_stop_retry(&e) =>
                                                                    {
                                                                        server_exhausted = true;
                                                                        walked_to_more = false;
                                                                        break;
                                                                    }
                                                                    Err(e) => {
                                                                        api_error =
                                                                            Some(e.to_string());
                                                                        walked_to_more = false;
                                                                        break;
                                                                    }
                                                                };
                                                            crate::chat::merge_group_history(
                                                                &mut t, &cm_old,
                                                            );
                                                            let new_len = t.messages.len();
                                                            {
                                                                let _wipe_lock = wipe_gate_clone
                                                                    .lock()
                                                                    .unwrap_or_else(|e| {
                                                                        e.into_inner()
                                                                    });
                                                                if session_matches_active(&s)
                                                                    && admission_scope.is_current_data()
                                                                    && crate::account_manager::account_epoch()
                                                                        == poll_epoch
                                                                    && wipe_gen_clone.load(
                                                                        std::sync::atomic::Ordering::SeqCst,
                                                                    ) == admission_wipe_gen
                                                                {
                                                                    let display_page =
                                                                        page_offset + page;
                                                                    let _ = gui_tx_clone.send(
                                                                        GuiEvent::HistoryStatusUpdate {
                                                                            text: format!(
                                                                                "⏳ Đang đồng bộ lịch sử cũ (trang {display_page}/{MAX_CLOUD_PAGES} — {new_len} tin nhắn)…"
                                                                            ),
                                                                            account_uin: uin.clone(),
                                                                        },
                                                                    );
                                                                    ctx_clone.request_repaint();
                                                                }
                                                            }
                                                            let (
                                                                more_after,
                                                                next_is_old,
                                                                resp_cursor,
                                                            ) = crate::chat::parse_cloud_page_meta(
                                                                &cm_old,
                                                            );
                                                            let next_cursor = resp_cursor
                                                                .filter(|nc| {
                                                                    crate::history_sync::is_server_msg_id(nc)
                                                                        && nc != &cursor
                                                                })
                                                                .or_else(|| {
                                                                    crate::history_sync::oldest_server_msg_id(
                                                                        &t.messages,
                                                                    )
                                                                    .filter(|nc| nc != &cursor)
                                                                });
                                                            match crate::history_sync::next_cloud_page_action(
                                                                &cursor,
                                                                is_old,
                                                                prev_len,
                                                                new_len,
                                                                more_after,
                                                                next_is_old,
                                                                next_cursor,
                                                            ) {
                                                                crate::history_sync::CloudPageAction::SwitchToOldStorage => {
                                                                    is_old = true;
                                                                    walked_to_more = true;
                                                                }
                                                                crate::history_sync::CloudPageAction::Continue {
                                                                    next_cursor: nc,
                                                                    next_is_old: nio,
                                                                } => {
                                                                    cursor = nc;
                                                                    is_old = nio;
                                                                    walked_to_more = true;
                                                                }
                                                                crate::history_sync::CloudPageAction::Stalled => {
                                                                    api_error = Some(
                                                                        "Con trỏ phân trang từ máy chủ không tiến thêm"
                                                                            .into(),
                                                                    );
                                                                    walked_to_more = false;
                                                                    break;
                                                                }
                                                                crate::history_sync::CloudPageAction::Exhausted => {
                                                                    server_exhausted = true;
                                                                    walked_to_more = false;
                                                                    break;
                                                                }
                                                            }
                                                            tokio::time::sleep(
                                                                std::time::Duration::from_millis(
                                                                    150,
                                                                ),
                                                            )
                                                            .await;
                                                        }
                                                        older_walk_changed =
                                                            persisted_fp(&t.messages)
                                                                != before_walk_fp;
                                                        if walked_to_more {
                                                            hit_page_cap_with_more = true;
                                                            pending_resume_checkpoint =
                                                                Some((cursor, is_old));
                                                        }
                                                    }
                                                }
                                            }
                                            let mut metadata_resolved = false;
                                            if current_req.is_group
                                                && !is_send2me
                                                && (crate::chat::is_generic_thread_name(&t.name)
                                                    || t.avatar.as_deref().unwrap_or("").is_empty())
                                            {
                                                let before_name = t.name.clone();
                                                let before_avatar = t.avatar.clone();
                                                crate::chat::resolve_thread_names(
                                                    &s,
                                                    std::slice::from_mut(&mut t),
                                                )
                                                .await;
                                                metadata_resolved = t.name != before_name
                                                    || t.avatar != before_avatar;
                                            }
                                            let cnt = t.messages.len();
                                            let has_thread_payload =
                                                !t.messages.is_empty() || !t.name.is_empty();
                                            let remote_msgs_changed =
                                                persisted_fp(&t.messages) != before_remote_fp;
                                            let needs_persist = has_thread_payload
                                                && (remote_msgs_changed
                                                    || metadata_resolved
                                                    || has_pending_unsaved);
                                            if !db_read_ok && cnt <= current_req.have {
                                                api_error = api_error.or(local_db_err);
                                            }
                                            let mut persist_err: Option<String> = None;
                                            if needs_persist {
                                                let snapshot = t.clone();
                                                let db_path_write = db_path.clone();
                                                let wipe_gate_write =
                                                    std::sync::Arc::clone(&wipe_gate_clone);
                                                let wipe_gen_write =
                                                    std::sync::Arc::clone(&wipe_gen_clone);
                                                let wipe_scope_write = admission_scope.clone();
                                                match tokio::task::spawn_blocking(move || {
                                                    let _wipe_lock = wipe_gate_write
                                                        .lock()
                                                        .unwrap_or_else(|e| e.into_inner());
                                                    if wipe_gen_write
                                                        .load(std::sync::atomic::Ordering::SeqCst)
                                                        != admission_wipe_gen
                                                        || !wipe_scope_write.is_current_data()
                                                    {
                                                        return Ok::<(), String>(());
                                                    }
                                                    let mut store =
                                                        crate::store::MessageStore::open(
                                                            &db_path_write,
                                                        )
                                                        .map_err(|e| e.to_string())?;
                                                    crate::store::persist_received_messages(
                                                        &mut store,
                                                        std::slice::from_ref(&snapshot),
                                                    )
                                                    .map_err(|e| e.to_string())?;
                                                    Ok::<(), String>(())
                                                })
                                                .await
                                                {
                                                    Ok(Ok(())) => {}
                                                    Ok(Err(e)) => persist_err = Some(e),
                                                    Err(e) => persist_err = Some(e.to_string()),
                                                }
                                            }
                                            let _wipe_lock = wipe_gate_clone
                                                .lock()
                                                .unwrap_or_else(|e| e.into_inner());
                                            let wipe_still_unchanged = wipe_gen_clone
                                                .load(std::sync::atomic::Ordering::SeqCst)
                                                == admission_wipe_gen;
                                            if wipe_still_unchanged {
                                                if persist_err.is_some() {
                                                    let mut pending_map = pending_persist_map_clone
                                                        .lock()
                                                        .unwrap_or_else(|e| e.into_inner());
                                                    pending_map
                                                        .insert(inflight_key.clone(), t.clone());
                                                } else {
                                                    pending_persist_map_clone
                                                        .lock()
                                                        .unwrap_or_else(|e| e.into_inner())
                                                        .remove(&inflight_key);
                                                    {
                                                        let mut win_map = db_window_map_clone
                                                            .lock()
                                                            .unwrap_or_else(|e| e.into_inner());
                                                        if db_read_ok {
                                                            if let Some(next_win) =
                                                                crate::history_sync::next_escalated_db_window(
                                                                    load_limit,
                                                                    raw_db_rows,
                                                                    cnt,
                                                                    current_req.have,
                                                                )
                                                            {
                                                                win_map.insert(
                                                                    inflight_key.clone(),
                                                                    next_win,
                                                                );
                                                            } else {
                                                                win_map.remove(&inflight_key);
                                                            }
                                                        }
                                                    }
                                                    {
                                                        let mut resume_map = cloud_resume_map_clone
                                                            .lock()
                                                            .unwrap_or_else(|e| e.into_inner());
                                                        if let Some(cp) = pending_resume_checkpoint
                                                        {
                                                            resume_map
                                                                .insert(inflight_key.clone(), cp);
                                                        } else if server_exhausted
                                                            || (ran_older_walk
                                                                && older_walk_changed)
                                                        {
                                                            resume_map.remove(&inflight_key);
                                                        }
                                                    }
                                                }
                                                if session_matches_active(&s)
                                                    && admission_scope.is_current_data()
                                                    && crate::account_manager::account_epoch()
                                                        == poll_epoch
                                                {
                                                    if has_thread_payload {
                                                        delivered_count = delivered_count.max(cnt);
                                                        let window_edge_ts =
                                                            crate::history_sync::history_window_edge(
                                                                // 1-1 rows have no cloud copy: never trim them.
                                                                db_read_ok
                                                                    && (current_req.is_group
                                                                        || is_send2me),
                                                                raw_db_rows,
                                                                load_limit,
                                                                &t.messages,
                                                            );
                                                        let _ = gui_tx_clone.send(
                                                            GuiEvent::HistoryThreadsLoaded {
                                                                threads: vec![t],
                                                                account_uin: uin.clone(),
                                                                epoch: poll_epoch,
                                                                user_initiated: current_req
                                                                    .user_initiated,
                                                                window_edge_ts,
                                                            },
                                                        );
                                                    }
                                                    let effective_raw_rows = if db_read_ok {
                                                        raw_db_rows
                                                    } else {
                                                        load_limit
                                                    };
                                                    let completed_ok = api_error.is_none()
                                                        && persist_err.is_none()
                                                        && db_read_ok
                                                        && !(hit_page_cap_with_more
                                                            && cnt <= current_req.have);
                                                    if let Some(err) = persist_err {
                                                        let _ = gui_tx_clone.send(
                                                            GuiEvent::HistoryStatusUpdate {
                                                                text: format!(
                                                                    "⚠️ Không thể lưu lịch sử vào máy ({err}) — bấm lại để thử lại"
                                                                ),
                                                                account_uin: uin.clone(),
                                                            },
                                                        );
                                                    } else if hit_page_cap_with_more
                                                        && cnt <= current_req.have
                                                        && api_error.is_none()
                                                    {
                                                        let _ = gui_tx_clone.send(
                                                            GuiEvent::HistoryStatusUpdate {
                                                                text: "⏳ Vẫn còn tin nhắn cũ hơn phía sau — bấm 'Tải thêm' để tiếp tục quét"
                                                                    .into(),
                                                                account_uin: uin.clone(),
                                                            },
                                                        );
                                                    } else {
                                                        match crate::history_sync::decide_history_load_outcome(
                                                            is_cloud_backed,
                                                            current_req.user_initiated,
                                                            current_req.have,
                                                            cnt,
                                                            effective_raw_rows,
                                                            load_limit,
                                                            server_exhausted,
                                                            api_error.is_some(),
                                                        ) {
                                                            crate::history_sync::HistoryLoadOutcome::LoadedMore {
                                                                added,
                                                            } => {
                                                                let _ = gui_tx_clone.send(
                                                                    GuiEvent::HistoryStatusUpdate {
                                                                        text: format!(
                                                                            "✅ Đã tải thêm {added} tin nhắn cũ ({cnt} tin trong hội thoại)"
                                                                        ),
                                                                        account_uin: uin.clone(),
                                                                    },
                                                                );
                                                            }
                                                            crate::history_sync::HistoryLoadOutcome::TransientError => {
                                                                if let Some(err) = api_error {
                                                                    let _ = gui_tx_clone.send(
                                                                        GuiEvent::HistoryStatusUpdate {
                                                                            text: format!(
                                                                                "⚠️ Không thể tải thêm tin nhắn cũ ({err}) — bấm lại để thử lại"
                                                                            ),
                                                                            account_uin: uin.clone(),
                                                                        },
                                                                    );
                                                                }
                                                            }
                                                            crate::history_sync::HistoryLoadOutcome::ReachedStart => {
                                                                let _ = gui_tx_clone.send(
                                                                    GuiEvent::HistoryReachedStart {
                                                                        thread_id: group_id.clone(),
                                                                        account_uin: uin.clone(),
                                                                    },
                                                                );
                                                            }
                                                            crate::history_sync::HistoryLoadOutcome::DirectChatLocalExhausted => {
                                                                let _ = gui_tx_clone.send(
                                                                    GuiEvent::HistoryStatusUpdate {
                                                                        text: "ℹ️ Đã hiển thị toàn bộ tin nhắn 1-1 đã lưu trên máy. Dùng 'Đồng bộ tin nhắn từ điện thoại' trong Cài đặt để lấy thêm tin cũ."
                                                                            .into(),
                                                                        account_uin: uin.clone(),
                                                                    },
                                                                );
                                                            }
                                                            crate::history_sync::HistoryLoadOutcome::Silent => {}
                                                        }
                                                    }
                                                    let _ = gui_tx_clone.send(
                                                        GuiEvent::HistoryLoadFinished {
                                                            thread_id: group_id.clone(),
                                                            account_uin: uin,
                                                            completed: completed_ok,
                                                        },
                                                    );
                                                    ctx_clone.request_repaint();
                                                }
                                            }
                                        }
                                    }
                                    // Atomic handoff: pop same-generation follow-up or remove entry under one lock.
                                    let next_req = {
                                        let mut map = inflight_map_clone
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner());
                                        let same_gen = crate::account_manager::account_epoch()
                                            == poll_epoch
                                            && wipe_gen_clone
                                                .load(std::sync::atomic::Ordering::SeqCst)
                                                == admission_wipe_gen;
                                        let followup = if same_gen {
                                            map.get_mut(&inflight_key)
                                                .filter(|e| e.owner_id == owner_id)
                                                .and_then(|entry| {
                                                    if performed_open_refresh {
                                                        entry.followup_refresh = None;
                                                    }
                                                    entry
                                                        .followup_explicit
                                                        .take()
                                                        .or_else(|| entry.followup_refresh.take())
                                                })
                                        } else {
                                            None
                                        };
                                        if followup.is_none()
                                            && map
                                                .get(&inflight_key)
                                                .is_some_and(|e| e.owner_id == owner_id)
                                        {
                                            map.remove(&inflight_key);
                                        }
                                        followup
                                    };
                                    match next_req {
                                        Some(mut req) => {
                                            req.have = req.have.max(delivered_count);
                                            current_req = req;
                                        }
                                        None => break,
                                    }
                                }
                            });
                        }
                        WorkerCmd::SendMessage {
                            to_id,
                            text,
                            is_group,
                            client_message_id,
                        } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                let uin = s.login.as_ref().map(|l| l.uin.clone()).unwrap_or_default();
                                let db = outbox_db(&uin);
                                // Claim a failed row atomically: by the retried bubble's
                                // cli id when present, else by this thread+text.
                                let retry_cli = (!client_message_id.is_empty()
                                    && client_message_id.bytes().all(|b| b.is_ascii_digit()))
                                .then(|| client_message_id.clone());
                                let claimed = match &db {
                                    Some(db) => {
                                        let (thread, body) = (to_id.clone(), text.clone());
                                        outbox_store(db.clone(), move |store| {
                                            match &retry_cli {
                                                Some(cli) => store
                                                    .claim_pending_send_for_retry_by_client_id(
                                                        &thread, cli,
                                                    ),
                                                None => {
                                                    store.claim_pending_send_for_retry(
                                                        &thread, &body,
                                                    )
                                                }
                                            }
                                        })
                                        .await
                                        .flatten()
                                    }
                                    None => None,
                                };
                                let client_id = match client_message_id
                                    .trim()
                                    .parse::<u64>()
                                    .ok()
                                    .filter(|id| *id != 0)
                                {
                                    Some(_) => crate::chat::resolve_send_client_id(
                                        &client_message_id,
                                        &to_id,
                                        &crate::chat::send_reservation_key_text(&text),
                                    ),
                                    None => match crate::chat::take_send_client_id(
                                        &to_id,
                                        &crate::chat::send_reservation_key_text(&text),
                                    ) {
                                        Some(id) => id,
                                        None => send_client_id(
                                            claimed.as_ref().map(|row| row.cli_msg_id.as_str()),
                                        ),
                                    },
                                };
                                if claimed.is_none() {
                                    if let Some(db) = &db {
                                        let row = crate::store::PendingSend {
                                            thread_id: to_id.clone(),
                                            kind: crate::store::PendingSendKind::Text,
                                            text: text.clone(),
                                            cli_msg_id: client_id.to_string(),
                                            is_group,
                                            ..Default::default()
                                        };
                                        // Queue + mark sending in one transaction: a crash
                                        // can never leave the row stuck in Pending.
                                        let _ = outbox_store(db.clone(), move |store| {
                                            store.queue_pending_send_sending(&row)
                                        })
                                        .await;
                                    }
                                }
                                if let Some(found_url) = crate::chat::extract_first_url(&text) {
                                    let meta = crate::chat::parse_link_metadata(&s, &found_url)
                                        .await
                                        .unwrap_or_else(|_| crate::chat::LinkMetadata {
                                            url: found_url.clone(),
                                            title: found_url.clone(),
                                            desc: String::new(),
                                            thumb: String::new(),
                                            src: "Liên kết".into(),
                                        });
                                    let _ =
                                        gui_tx_clone.send(GuiEvent::LinkPreviewReady(meta.clone()));
                                    match crate::chat::send_link_message_with_client_id(
                                        &s, &to_id, &text, &meta, is_group, client_id)
                                    .await
                                    {
                                        Ok(resp) => {
                                            let msg_id = extract_msg_id(&resp);
                                            let now = crate::ui::clock();
                                            let final_id = if msg_id.is_empty() {
                                                format!("out_{client_id}")
                                            } else {
                                                msg_id
                                            };
                                            let msg = ChatMessage {
                                                id: final_id,
                                                client_message_id: client_id.to_string(),
                                                sender: "Tôi".into(),
                                                text,
                                                time: now,
                                                is_outgoing: true,
                                                ts: (crate::login::unix_now() * 1000) as i64,
                                                delivery: crate::message_model::DeliveryState::ServerAccepted,
                                                link_url: Some(meta.url),
                                                link_title: if meta.title.is_empty() {
                                                    None
                                                } else {
                                                    Some(meta.title)
                                                },
                                                link_desc: if meta.desc.is_empty() {
                                                    None
                                                } else {
                                                    Some(meta.desc)
                                                },
                                                link_thumb: if meta.thumb.is_empty() {
                                                    None
                                                } else {
                                                    Some(meta.thumb)
                                                },
                                                link_src: if meta.src.is_empty() {
                                                    None
                                                } else {
                                                    Some(meta.src)
                                                },
                                                ..Default::default()
                                            };
                                            let _ = gui_tx_clone.send(GuiEvent::AttachmentSent {
                                                thread_id: to_id,
                                                msg,
                                            });
                                            if let Some(db) = &db {
                                                let cli = client_id.to_string();
                                                let _ = outbox_store(db.clone(), move |store| {
                                                    store.clear_pending_send(&cli)
                                                })
                                                .await;
                                            }
                                            ctx_clone.request_repaint();
                                            return;
                                        }
                                        Err(e) => {
                                            let err_s = e.to_string();
                                            crate::logger::log_error("gui::send_link", &err_s);
                                            if let Some(db) = &db {
                                                let (cli, err) = (client_id.to_string(), err_s.clone());
                                                let _ = outbox_store(db.clone(), move |store| {
                                                    store.mark_pending_send_failed(&cli, &err)
                                                })
                                                .await;
                                            }
                                            let _ = gui_tx_clone.send(GuiEvent::SendFailed {
                                                thread_id: to_id,
                                                text,
                                                error: err_s,
                                                client_message_id: Some(client_id.to_string()),
                                            });
                                            ctx_clone.request_repaint();
                                            return;
                                        }
                                    }
                                }

                                let res = if is_group {
                                    crate::chat::send_group_message_with_client_id(&s, &to_id, &text, client_id).await
                                } else {
                                    crate::chat::send_message_with_client_id(&s, &to_id, &text, client_id).await
                                };
                                match res {
                                    Ok(resp) => {
                                        let msg_id = extract_msg_id(&resp);
                                        if let Some(db) = &db {
                                            let cli = client_id.to_string();
                                            let _ = outbox_store(db.clone(), move |store| {
                                                store.clear_pending_send(&cli)
                                            })
                                            .await;
                                        }
                                        let _ = gui_tx_clone.send(GuiEvent::MessageSent {
                                            client_message_id: client_id.to_string(),
                                            thread_id: to_id,
                                            text,
                                            msg_id,
                                        });
                                        ctx_clone.request_repaint();
                                    }
                                    Err(e) => {
                                        let err_s = e.to_string();
                                        crate::logger::log_error("gui::send_message", &err_s);
                                        if let Some(db) = &db {
                                            let (cli, err) = (client_id.to_string(), err_s.clone());
                                            let _ = outbox_store(db.clone(), move |store| {
                                                store.mark_pending_send_failed(&cli, &err)
                                            })
                                            .await;
                                        }
                                        let _ = gui_tx_clone.send(GuiEvent::SendFailed {
                                            thread_id: to_id,
                                            text,
                                            error: err_s.clone(),
                                            client_message_id: Some(client_id.to_string()),
                                        });
                                        if crate::session::SessionStatus::from_error(&e)
                                            == crate::session::SessionStatus::Expired
                                        {
                                            if !QR_LOGIN_ACTIVE.load(std::sync::atomic::Ordering::SeqCst)
                                                && session_matches_active(&s)
                                            {
                                                let had_login = {
                                                    let mut sl = session_clone.lock().await;
                                                    if sl.login.is_none() {
                                                        false
                                                    } else {
                                                        sl.mark_expired();
                                                        let _ = sl.save_to_file("session.json");
                                                        sl.logout();
                                                        true
                                                    }
                                                };
                                                if had_login
                                                    && !QR_LOGIN_ACTIVE.swap(true, std::sync::atomic::Ordering::SeqCst)
                                                {
                                                    let _ = gui_tx_clone.send(GuiEvent::SessionExpired(
                                                        "Không thể gửi vì phiên zpw_sek đã hết hạn".into(),
                                                    ));
                                                    if let Some(tx) = WORKER_TX.get() {
                                                        let _ = tx.send(WorkerCmd::RequestQr);
                                                    }
                                                }
                                            }
                                        }
                                        ctx_clone.request_repaint();
                                    }
                                }
                            });
                        }
                        WorkerCmd::SendQuote {
                            to_id,
                            text,
                            quoted,
                            is_group,
                            client_message_id,
                        } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                let uin = s.login.as_ref().map(|l| l.uin.clone()).unwrap_or_default();
                                let db = outbox_db(&uin);
                                let outbox_text = quote_outbox_key(&quoted, &text);
                                let retry_by_id = (!client_message_id.is_empty()
                                    && client_message_id.bytes().all(|b| b.is_ascii_digit()))
                                .then(|| client_message_id.clone());
                                let claimed_cli = match &db {
                                    Some(db) => {
                                        let (thread, key) =
                                            (to_id.clone(), outbox_text.clone());
                                        let by_id = retry_by_id.clone();
                                        outbox_store(db.clone(), move |store| {
                                            match &by_id {
                                                Some(cli) => match store
                                                    .claim_pending_send_for_retry_by_client_id(
                                                        &thread, cli,
                                                    )? {
                                                    Some(row) => Ok(Some(row)),
                                                    None => store
                                                        .claim_pending_send_for_retry(
                                                            &thread, &key,
                                                        ),
                                                },
                                                None => store.claim_pending_send_for_retry(
                                                    &thread, &key,
                                                ),
                                            }
                                        })
                                        .await
                                        .flatten()
                                        .map(|row| row.cli_msg_id)
                                    }
                                    None => None,
                                };
                                let client_id = match client_message_id
                                    .trim()
                                    .parse::<u64>()
                                    .ok()
                                    .filter(|id| *id != 0)
                                {
                                    Some(_) => crate::chat::resolve_send_client_id(
                                        &client_message_id,
                                        &to_id,
                                        &crate::chat::send_reservation_key_text(&text),
                                    ),
                                    None => match crate::chat::take_send_client_id(
                                        &to_id,
                                        &crate::chat::send_reservation_key_text(&text),
                                    ) {
                                        Some(id) => id,
                                        None => send_client_id(
                                            claimed_cli.as_deref().or(retry_by_id.as_deref()),
                                        ),
                                    },
                                };
                                let row = crate::store::PendingSend {
                                    thread_id: to_id.clone(),
                                    kind: crate::store::PendingSendKind::Text,
                                    text: outbox_text,
                                    cli_msg_id: client_id.to_string(),
                                    is_group,
                                    ..Default::default()
                                };
                                outbox_begin(db.as_ref(), row).await;
                                match crate::chat::send_quote_message_with_client_id(
                                    &s, &to_id, &text, &quoted, is_group, client_id)
                                .await
                                {
                                    Ok(resp) => {
                                        outbox_finish(db.as_ref(), &client_id.to_string(), None)
                                            .await;
                                        let _ = gui_tx_clone.send(GuiEvent::QuoteSent {
                                            client_message_id: client_id.to_string(),
                                            thread_id: to_id,
                                            text,
                                            msg_id: extract_msg_id(&resp),
                                            quoted,
                                        });
                                    }
                                    Err(e) => {
                                        let err_s = e.to_string();
                                        crate::logger::log_error("gui::send_quote", &err_s);
                                        outbox_finish(
                                            db.as_ref(),
                                            &client_id.to_string(),
                                            Some(&err_s),
                                        )
                                        .await;
                                        let _ = gui_tx_clone.send(GuiEvent::SendFailed {
                                            thread_id: to_id,
                                            text,
                                            error: err_s,
                                            client_message_id: Some(client_id.to_string()),
                                        });
                                    }
                                }
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::Forward {
                            target_id,
                            target_is_group,
                            msg,
                            target_name,
                        } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                let uin = s.login.as_ref().map(|l| l.uin.clone()).unwrap_or_default();
                                let db = outbox_db(&uin);
                                let outbox_text = forward_outbox_key(&msg);
                                let retry_cli = match &db {
                                    Some(db) => {
                                        let (thread, key) =
                                            (target_id.clone(), outbox_text.clone());
                                        outbox_store(db.clone(), move |store| {
                                            store.claim_pending_send_for_retry(&thread, &key)
                                        })
                                        .await
                                        .flatten()
                                        .map(|row| row.cli_msg_id)
                                    }
                                    None => None,
                                };
                                let client_id = send_client_id(retry_cli.as_deref());
                                let row = crate::store::PendingSend {
                                    thread_id: target_id.clone(),
                                    kind: crate::store::PendingSendKind::Text,
                                    text: outbox_text,
                                    cli_msg_id: client_id.to_string(),
                                    is_group: target_is_group,
                                    ..Default::default()
                                };
                                outbox_begin(db.as_ref(), row).await;
                                let res = crate::chat::forward_message_with_client_id(
                                    &s,
                                    &target_id,
                                    target_is_group,
                                    &msg, client_id)
                                .await;
                                match res {
                                    Ok(resp) if resp_error_code(&resp).is_none() => {
                                        outbox_finish(db.as_ref(), &client_id.to_string(), None)
                                            .await;
                                        emit_forward_sent_events(
                                            &gui_tx_clone,
                                            &target_id,
                                            &msg,
                                            client_id,
                                            &resp,
                                        );
                                        let _ = gui_tx_clone.send(GuiEvent::ForwardFinished {
                                            target_name: target_name.clone(),
                                            error: None,
                                            sent: 1,
                                            total: 1,
                                        });
                                    }
                                    Ok(resp) => {
                                        let err_s = format!(
                                            "server error {}",
                                            resp_error_code(&resp).unwrap_or(0)
                                        );
                                        crate::logger::log_error("gui::forward", &err_s);
                                        outbox_finish(
                                            db.as_ref(),
                                            &client_id.to_string(),
                                            Some(&err_s),
                                        )
                                        .await;
                                        let _ = gui_tx_clone.send(GuiEvent::ForwardFinished {
                                            target_name,
                                            error: Some(err_s),
                                            sent: 0,
                                            total: 1,
                                        });
                                    }
                                    Err(e) => {
                                        let err_s = e.to_string();
                                        crate::logger::log_error("gui::forward", &err_s);
                                        outbox_finish(
                                            db.as_ref(),
                                            &client_id.to_string(),
                                            Some(&err_s),
                                        )
                                        .await;
                                        let _ = gui_tx_clone.send(GuiEvent::ForwardFinished {
                                            target_name,
                                            error: Some(err_s),
                                            sent: 0,
                                            total: 1,
                                        });
                                    }
                                }
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::ForwardMany {
                            target_id,
                            target_is_group,
                            msgs,
                            target_name,
                        } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                let total = msgs.len();
                                let mut sent = 0usize;
                                let mut last_error: Option<String> = None;
                                for msg in &msgs {
                                    let client_id = crate::chat::next_client_message_id();
                                    let res = crate::chat::forward_message_with_client_id(
                                        &s,
                                        &target_id,
                                        target_is_group,
                                        msg,
                                        client_id,
                                    )
                                    .await;
                                    match res {
                                        Ok(resp) if resp_error_code(&resp).is_none() => {
                                            sent += 1;
                                            emit_forward_sent_events(
                                                &gui_tx_clone,
                                                &target_id,
                                                msg,
                                                client_id,
                                                &resp,
                                            );
                                        }
                                        Ok(resp) => {
                                            let err_s = format!(
                                                "server error {}",
                                                resp_error_code(&resp).unwrap_or(0)
                                            );
                                            crate::logger::log_error("gui::forward_many", &err_s);
                                            last_error = Some(err_s);
                                        }
                                        Err(e) => {
                                            let err_s = e.to_string();
                                            crate::logger::log_error("gui::forward_many", &err_s);
                                            last_error = Some(err_s);
                                        }
                                    }
                                }
                                let error = if sent == total {
                                    None
                                } else {
                                    Some(last_error.unwrap_or_else(|| {
                                        "lỗi không xác định".to_string()
                                    }))
                                };
                                let _ = gui_tx_clone.send(GuiEvent::ForwardFinished {
                                    target_name,
                                    error,
                                    sent,
                                    total,
                                });
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::React {
                            to_id,
                            is_group,
                            msg,
                            reaction,
                        } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                let res = crate::chat::send_reaction(
                                    &s, &to_id, is_group, &msg, &reaction,
                                )
                                .await;
                                match res {
                                    Ok(resp) if resp_error_code(&resp).is_none() => {
                                        let _ = gui_tx_clone.send(GuiEvent::Reacted {
                                            thread_id: to_id,
                                            msg_id: msg.id.clone(),
                                            ts: msg.ts,
                                            reaction,
                                        });
                                    }
                                    Ok(resp) => {
                                        let err_s = format!(
                                            "server error {}",
                                            resp_error_code(&resp).unwrap_or(0)
                                        );
                                        crate::logger::log_error("gui::react", &err_s);
                                        let _ = gui_tx_clone.send(GuiEvent::StatusUpdate(format!(
                                            "Thả cảm xúc thất bại: {err_s}"
                                        )));
                                    }
                                    Err(e) => {
                                        crate::logger::log_error("gui::react", &e.to_string());
                                        let _ = gui_tx_clone.send(GuiEvent::StatusUpdate(format!(
                                            "Thả cảm xúc thất bại: {e}"
                                        )));
                                    }
                                }
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::DeleteForMe {
                            to_id,
                            is_group,
                            msg,
                        } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                let is_restored = msg.is_restored();
                                let restored_without_server_id =
                                    is_restored && msg.action_message_id().is_err();
                                let local_only = if is_restored {
                                    restored_without_server_id
                                } else {
                                    msg.id.is_empty()
                                        || msg.id.starts_with("out_")
                                        || msg.id.starts_with("local_")
                                };
                                if restored_without_server_id && !session_matches_active(&s) {
                                    return;
                                }
                                let res: anyhow::Result<serde_json::Value> = if local_only {
                                    Ok(serde_json::json!({}))
                                } else {
                                    crate::chat::delete_message_for_me(&s, &to_id, is_group, &msg)
                                        .await
                                };
                                match res {
                                    Ok(resp) if resp_error_code(&resp).is_none() => {
                                        let uin = s.login.as_ref().map(|l| l.uin.as_str()).unwrap_or_default();
                                        let db_path = crate::store::db_path_for_account(uin);
                                        let (tid, mid, ts) =
                                            (to_id.clone(), msg.storage_message_id().to_owned(), msg.ts);
                                        let deleted = tokio::task::spawn_blocking(move || {
                                            anyhow::ensure!(
                                                !restored_without_server_id || !mid.trim().is_empty(),
                                                "Thiếu mã cục bộ của tin nhắn đã khôi phục"
                                            );
                                            let mut store = crate::store::MessageStore::open(&db_path)?;
                                            store.delete_message(&tid, &mid, ts)
                                        })
                                        .await;
                                        if session_matches_active(&s) {
                                            let event = if restored_without_server_id && !matches!(deleted, Ok(Ok(()))) {
                                                GuiEvent::StatusUpdate("Không thể xóa tin nhắn đã khôi phục khỏi dữ liệu cục bộ".into())
                                            } else {
                                                GuiEvent::MessageDeleted {
                                                    thread_id: to_id,
                                                    msg_id: if restored_without_server_id || msg.id.is_empty() {
                                                        msg.storage_message_id().to_owned()
                                                    } else {
                                                        msg.id
                                                    },
                                                    ts: msg.ts,
                                                }
                                            };
                                            let _ = gui_tx_clone.send(event);
                                        }
                                    }
                                    Ok(resp) => {
                                        let err_s = format!(
                                            "server error {}",
                                            resp_error_code(&resp).unwrap_or(0)
                                        );
                                        crate::logger::log_error("gui::delete", &err_s);
                                        let _ = gui_tx_clone.send(GuiEvent::StatusUpdate(format!(
                                            "Xóa tin nhắn thất bại: {err_s}"
                                        )));
                                    }
                                    Err(e) => {
                                        crate::logger::log_error("gui::delete", &e.to_string());
                                        let _ = gui_tx_clone.send(GuiEvent::StatusUpdate(format!(
                                            "Xóa tin nhắn thất bại: {e}"
                                        )));
                                    }
                                }
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::RecallMessage {
                            to_id,
                            is_group,
                            msg,
                        } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                let local_only = !msg.is_restored()
                                    && (msg.id.is_empty()
                                        || msg.id.starts_with("out_")
                                        || msg.id.starts_with("local_"));
                                if local_only {
                                    let _ = gui_tx_clone.send(GuiEvent::StatusUpdate(
                                        "Không thể thu hồi: tin nhắn chưa có mã máy chủ, vui lòng thử lại sau vài giây"
                                            .into(),
                                    ));
                                    ctx_clone.request_repaint();
                                    return;
                                }
                                match crate::chat::recall_message(&s, &to_id, is_group, &msg).await
                                {
                                    Ok(resp) if resp_error_code(&resp).is_none() => {
                                        if msg.is_outgoing {
                                            let uin = s.login.as_ref().map(|l| l.uin.as_str()).unwrap_or_default();
                                            let db_path = crate::store::db_path_for_account(uin);
                                            let (tid, mid, ts) =
                                                (to_id.clone(), msg.storage_message_id().to_owned(), msg.ts);
                                            let _ = tokio::task::spawn_blocking(move || {
                                                if let Ok(mut store) = crate::store::MessageStore::open(&db_path) {
                                                    let _ = store.mark_outgoing_recalled(&tid, &mid, ts);
                                                }
                                            }).await;
                                        }
                                        if !session_matches_active(&s) {
                                            return;
                                        }
                                        let _ = gui_tx_clone.send(GuiEvent::MessageRecalled {
                                            thread_id: to_id,
                                            msg_id: if msg.id.is_empty() { msg.storage_message_id().to_owned() } else { msg.id },
                                            ts: msg.ts,
                                        });
                                    }
                                    Ok(resp) => {
                                        let err_s = format!(
                                            "server error {}",
                                            resp_error_code(&resp).unwrap_or(-1)
                                        );
                                        crate::logger::log_error("gui::recall", &err_s);
                                        let _ = gui_tx_clone.send(GuiEvent::StatusUpdate(format!(
                                            "Thu hồi thất bại trên máy chủ: {err_s}"
                                        )));
                                    }
                                    Err(e) => {
                                        let err_s = e.to_string();
                                        crate::logger::log_error("gui::recall", &err_s);
                                        let _ = gui_tx_clone.send(GuiEvent::StatusUpdate(format!(
                                            "Thu hồi thất bại trên máy chủ: {err_s}"
                                        )));
                                    }
                                }
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::EditMessageCommit {
                            to_id,
                            is_group,
                            old_msg,
                            new_text,
                        } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                let uin = s
                                    .login
                                    .as_ref()
                                    .map(|l| l.uin.clone())
                                    .unwrap_or_default();
                                let db = outbox_db(&uin);
                                let old_id = old_msg.id.clone();
                                let old_text = old_msg.text.clone();
                                let client_id = crate::chat::next_client_message_id();
                                let cli = client_id.to_string();
                                let staged = crate::store::PendingSend {
                                    thread_id: to_id.clone(),
                                    kind: crate::store::PendingSendKind::Text,
                                    text: edit_pending_outbox_key(&old_msg, &new_text),
                                    cli_msg_id: cli.clone(),
                                    is_group,
                                    ..Default::default()
                                };
                                outbox_begin(db.as_ref(), staged).await;
                                let local_only = old_id.is_empty()
                                    || old_id.starts_with("out_")
                                    || old_id.starts_with("local_");
                                let mut recall_failed = false;
                                let mut recall_err = String::new();
                                if !local_only {
                                    if let Err(e) = crate::chat::recall_message(
                                        &s, &to_id, is_group, &old_msg,
                                    )
                                    .await
                                    {
                                        recall_failed = true;
                                        recall_err = e.to_string();
                                    }
                                }
                                if edit_recall_decision(recall_failed)
                                    == EditRecallDecision::Abort
                                {
                                    outbox_finish(db.as_ref(), &cli, None).await;
                                    crate::logger::log_error("gui::edit", &recall_err);
                                    let _ = gui_tx_clone.send(GuiEvent::StatusUpdate(format!(
                                        "Sửa tin nhắn thất bại: {recall_err}"
                                    )));
                                    ctx_clone.request_repaint();
                                    return;
                                }
                                outbox_mark_edit_recalled(
                                    db.as_ref(),
                                    &cli,
                                    &edit_recalled_outbox_key(&old_msg, &new_text),
                                )
                                .await;
                                let res = if is_group {
                                    crate::chat::send_group_message_with_client_id(
                                        &s, &to_id, &new_text, client_id,
                                    )
                                    .await
                                } else {
                                    crate::chat::send_message_with_client_id(
                                        &s, &to_id, &new_text, client_id,
                                    )
                                    .await
                                };
                                match res {
                                    Ok(resp) if resp_error_code(&resp).is_none() => {
                                        outbox_finish(db.as_ref(), &cli, None).await;
                                        let msg_id = extract_msg_id(&resp);
                                        let final_id = if msg_id.is_empty() {
                                            format!("out_{client_id}")
                                        } else {
                                            msg_id
                                        };
                                        let _ = gui_tx_clone.send(GuiEvent::MessageEdited {
                                            thread_id: to_id,
                                            old_msg_id: old_id,
                                            old_text,
                                            new_text,
                                            new_msg_id: final_id,
                                            new_ts: (crate::login::unix_now() * 1000) as i64,
                                        });
                                    }
                                    Ok(resp) => {
                                        let err_s = format!(
                                            "server error {}",
                                            resp_error_code(&resp).unwrap_or(0)
                                        );
                                        crate::logger::log_error("gui::edit", &err_s);
                                        outbox_finish(db.as_ref(), &cli, Some(&err_s)).await;
                                        let _ = gui_tx_clone.send(GuiEvent::SendFailed {
                                            thread_id: to_id,
                                            text: new_text,
                                            error: err_s,
                                            client_message_id: Some(cli),
                                        });
                                    }
                                    Err(e) => {
                                        let err_s = e.to_string();
                                        crate::logger::log_error("gui::edit", &err_s);
                                        outbox_finish(db.as_ref(), &cli, Some(&err_s)).await;
                                        let _ = gui_tx_clone.send(GuiEvent::SendFailed {
                                            thread_id: to_id,
                                            text: new_text,
                                            error: err_s,
                                            client_message_id: Some(cli),
                                        });
                                    }
                                }
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::SendSticker {
                            to_id,
                            sticker_id,
                            cate_id,
                            sticker_type,
                            is_group,
                        } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            if cate_id == AMI_FAT_CAT_CATE_ID {
                                if let Some((_lbl, png_bytes, gif_bytes)) =
                                    get_ami_fat_cat_gif(sticker_id)
                                {
                                    tokio::spawn(async move {
                                        let idx = sticker_id.saturating_sub(999000);
                                        let gif_path =
                                            crate::account_manager::ensure_media_cache_dir()
                                                .join(format!("ami_fat_cat_{idx:02}.gif"));
                                        if !gif_path.exists() {
                                            let _ = std::fs::write(&gif_path, gif_bytes);
                                        }
                                        let key = format!("stk_{cate_id}_{sticker_id}");
                                        if let Ok(dyn_img) = image::load_from_memory(png_bytes) {
                                            let rgba = dyn_img.to_rgba8();
                                            let size =
                                                [rgba.width() as usize, rgba.height() as usize];
                                            let pixels = rgba.as_flat_samples();
                                            let color_img =
                                                egui::ColorImage::from_rgba_unmultiplied(
                                                    size,
                                                    pixels.as_slice(),
                                                );
                                            let _ = gui_tx_clone
                                                .send(GuiEvent::StickerImageReady {
                                                    key,
                                                    image: color_img,
                                                });
                                        }
                                        let s = session_clone.lock().await.clone();
                                        let client_id = crate::chat::next_client_message_id();
                                        let ami_tag = format!("#ami_fat_cat_{idx:02}");
                                        match crate::chat::send_attachment(
                                            &s, &to_id, is_group, &gif_path, &ami_tag,
                                        )
                                        .await
                                        {
                                            Ok((_resp, cm)) => {
                                                let _ = gui_tx_clone.send(GuiEvent::StickerSent {
                                                    client_message_id: cm.client_message_id,
                                                    thread_id: to_id,
                                                    msg_id: cm.id,
                                                    sticker_id,
                                                    cate_id,
                                                    sticker_type,
                                                });
                                            }
                                            Err(e) => {
                                                let err_s = e.to_string();
                                                crate::logger::log_error(
                                                    "gui::send_ami_sticker",
                                                    &err_s,
                                                );
                                                let _ = gui_tx_clone.send(GuiEvent::StickerSent {
                                                    client_message_id: client_id.to_string(),
                                                    thread_id: to_id,
                                                    msg_id: format!("out_{client_id}"),
                                                    sticker_id,
                                                    cate_id,
                                                    sticker_type,
                                                });
                                            }
                                        }
                                        ctx_clone.request_repaint();
                                    });
                                    continue;
                                }
                            }
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                let uin = s.login.as_ref().map(|l| l.uin.clone()).unwrap_or_default();
                                let db = outbox_db(&uin);
                                let client_id = crate::chat::take_send_client_id(
                                    &to_id,
                                    &crate::chat::send_reservation_key_sticker(
                                        sticker_id,
                                        cate_id,
                                    ),
                                )
                                .unwrap_or_else(crate::chat::next_client_message_id);
                                let row = crate::store::PendingSend {
                                    thread_id: to_id.clone(),
                                    kind: crate::store::PendingSendKind::Media,
                                    attachment_ref: sticker_outbox_ref(
                                        sticker_id,
                                        cate_id,
                                        sticker_type,
                                    ),
                                    cli_msg_id: client_id.to_string(),
                                    is_group,
                                    ..Default::default()
                                };
                                outbox_begin(db.as_ref(), row).await;
                                let res = crate::chat::send_sticker_with_client_id(
                                    &s,
                                    &to_id,
                                    sticker_id,
                                    cate_id,
                                    sticker_type,
                                    is_group, client_id)
                                .await;
                                match res {
                                    Ok(resp) => {
                                        outbox_finish(db.as_ref(), &client_id.to_string(), None)
                                            .await;
                                        let msg_id = resp
                                            .get("data")
                                            .and_then(|d| d.get("msgId"))
                                            .and_then(|v| match v {
                                                serde_json::Value::String(s) => Some(s.clone()),
                                                serde_json::Value::Number(n) => Some(n.to_string()),
                                                _ => None,
                                            })
                                            .unwrap_or_default();
                                        let _ = gui_tx_clone.send(GuiEvent::StickerSent {
                                            client_message_id: client_id.to_string(),
                                            thread_id: to_id,
                                            msg_id,
                                            sticker_id,
                                            cate_id,
                                            sticker_type,
                                        });
                                        ctx_clone.request_repaint();
                                    }
                                    Err(e) => {
                                        let err_s = e.to_string();
                                        crate::logger::log_error("gui::send_sticker", &err_s);
                                        outbox_finish(
                                            db.as_ref(),
                                            &client_id.to_string(),
                                            Some(&err_s),
                                        )
                                        .await;
                                        let _ = gui_tx_clone.send(GuiEvent::SendFailed {
                                            thread_id: to_id,
                                            text: String::new(),
                                            error: err_s.clone(),
                                            client_message_id: Some(client_id.to_string()),
                                        });
                                        if crate::session::SessionStatus::from_error(&e)
                                            == crate::session::SessionStatus::Expired
                                        {
                                            if !QR_LOGIN_ACTIVE.load(std::sync::atomic::Ordering::SeqCst)
                                                && session_matches_active(&s)
                                            {
                                                let had_login = {
                                                    let mut sl = session_clone.lock().await;
                                                    if sl.login.is_none() {
                                                        false
                                                    } else {
                                                        sl.mark_expired();
                                                        let _ = sl.save_to_file("session.json");
                                                        sl.logout();
                                                        true
                                                    }
                                                };
                                                if had_login
                                                    && !QR_LOGIN_ACTIVE.swap(true, std::sync::atomic::Ordering::SeqCst)
                                                {
                                                    let _ = gui_tx_clone.send(GuiEvent::SessionExpired(
                                                        "Không thể gửi nhãn dán vì phiên zpw_sek đã hết hạn"
                                                            .into(),
                                                    ));
                                                    if let Some(tx) = WORKER_TX.get() {
                                                        let _ = tx.send(WorkerCmd::RequestQr);
                                                    }
                                                }
                                            }
                                        }
                                        ctx_clone.request_repaint();
                                    }
                                }
                            });
                        }
                        WorkerCmd::SendContactCard {
                            to_id,
                            contact_uid,
                            contact_name: _,
                            is_group,
                        } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                let uin = s.login.as_ref().map(|l| l.uin.clone()).unwrap_or_default();
                                let db = outbox_db(&uin);
                                let client_id = crate::chat::take_send_client_id(
                                    &to_id,
                                    &crate::chat::send_reservation_key_contact(&contact_uid),
                                )
                                .unwrap_or_else(crate::chat::next_client_message_id);
                                let row = crate::store::PendingSend {
                                    thread_id: to_id.clone(),
                                    kind: crate::store::PendingSendKind::Media,
                                    attachment_ref: contact_card_outbox_ref(&contact_uid),
                                    cli_msg_id: client_id.to_string(),
                                    is_group,
                                    ..Default::default()
                                };
                                outbox_begin(db.as_ref(), row).await;
                                let res = crate::chat::send_contact_card_with_client_id(
                                    &s,
                                    &to_id,
                                    &contact_uid,
                                    is_group,
                                    client_id,
                                )
                                .await;
                                match res {
                                    Ok(resp) => {
                                        outbox_finish(db.as_ref(), &client_id.to_string(), None)
                                            .await;
                                        let msg_id = resp
                                            .get("data")
                                            .and_then(|d| d.get("msgId"))
                                            .and_then(|v| match v {
                                                serde_json::Value::String(s) => Some(s.clone()),
                                                serde_json::Value::Number(n) => Some(n.to_string()),
                                                _ => None,
                                            })
                                            .unwrap_or_default();
                                        let _ = gui_tx_clone.send(GuiEvent::ContactCardSent {
                                            client_message_id: client_id.to_string(),
                                            thread_id: to_id,
                                            msg_id,
                                            contact_uid,
                                        });
                                        ctx_clone.request_repaint();
                                    }
                                    Err(e) => {
                                        let err_s = e.to_string();
                                        crate::logger::log_error("gui::send_contact_card", &err_s);
                                        outbox_finish(
                                            db.as_ref(),
                                            &client_id.to_string(),
                                            Some(&err_s),
                                        )
                                        .await;
                                        let _ = gui_tx_clone.send(GuiEvent::SendFailed {
                                            thread_id: to_id,
                                            text: String::new(),
                                            error: err_s.clone(),
                                            client_message_id: Some(client_id.to_string()),
                                        });
                                        if crate::session::SessionStatus::from_error(&e)
                                            == crate::session::SessionStatus::Expired
                                        {
                                            if !QR_LOGIN_ACTIVE.load(std::sync::atomic::Ordering::SeqCst)
                                                && session_matches_active(&s)
                                            {
                                                let had_login = {
                                                    let mut sl = session_clone.lock().await;
                                                    if sl.login.is_none() {
                                                        false
                                                    } else {
                                                        sl.mark_expired();
                                                        let _ = sl.save_to_file("session.json");
                                                        sl.logout();
                                                        true
                                                    }
                                                };
                                                if had_login
                                                    && !QR_LOGIN_ACTIVE.swap(true, std::sync::atomic::Ordering::SeqCst)
                                                {
                                                    let _ = gui_tx_clone.send(GuiEvent::SessionExpired(
                                                        "Không thể gửi danh thiếp vì phiên zpw_sek đã hết hạn"
                                                            .into(),
                                                    ));
                                                    if let Some(tx) = WORKER_TX.get() {
                                                        let _ = tx.send(WorkerCmd::RequestQr);
                                                    }
                                                }
                                            }
                                        }
                                        ctx_clone.request_repaint();
                                    }
                                }
                            });
                        }
                        WorkerCmd::SendGif {
                            to_id,
                            gif,
                            is_group,
                            client_message_id,
                        } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                let uin = s.login.as_ref().map(|l| l.uin.clone()).unwrap_or_default();
                                let db = outbox_db(&uin);
                                let key = crate::chat::send_reservation_key_gif(&gif.id, &gif.href);
                                let client_id = crate::chat::resolve_send_client_id(
                                    &client_message_id,
                                    &to_id,
                                    &key,
                                );
                                let row = crate::store::PendingSend {
                                    thread_id: to_id.clone(),
                                    kind: crate::store::PendingSendKind::Media,
                                    attachment_ref: gif_outbox_ref(&gif),
                                    cli_msg_id: client_id.to_string(),
                                    is_group,
                                    ..Default::default()
                                };
                                outbox_begin(db.as_ref(), row).await;
                                let res = crate::chat::send_gif_with_client_id(
                                    &s, &to_id, &gif, is_group, client_id,
                                )
                                .await;
                                match res {
                                    Ok(resp) => {
                                        outbox_finish(db.as_ref(), &client_id.to_string(), None)
                                            .await;
                                        let msg_id = extract_msg_id(&resp);
                                        let _ = gui_tx_clone.send(GuiEvent::GifSent {
                                            client_message_id: client_id.to_string(),
                                            thread_id: to_id,
                                            msg_id,
                                            gif_id: gif.id.clone(),
                                            gif,
                                        });
                                        ctx_clone.request_repaint();
                                    }
                                    Err(e) => {
                                        let err_s = e.to_string();
                                        crate::logger::log_error("gui::send_gif", &err_s);
                                        outbox_finish(
                                            db.as_ref(),
                                            &client_id.to_string(),
                                            Some(&err_s),
                                        )
                                        .await;
                                        let _ = gui_tx_clone.send(GuiEvent::SendFailed {
                                            thread_id: to_id,
                                            text: String::new(),
                                            error: err_s.clone(),
                                            client_message_id: Some(client_id.to_string()),
                                        });
                                        if crate::session::SessionStatus::from_error(&e)
                                            == crate::session::SessionStatus::Expired
                                        {
                                            if !QR_LOGIN_ACTIVE.load(std::sync::atomic::Ordering::SeqCst)
                                                && session_matches_active(&s)
                                            {
                                                let had_login = {
                                                    let mut sl = session_clone.lock().await;
                                                    if sl.login.is_none() {
                                                        false
                                                    } else {
                                                        sl.mark_expired();
                                                        let _ = sl.save_to_file("session.json");
                                                        sl.logout();
                                                        true
                                                    }
                                                };
                                                if had_login
                                                    && !QR_LOGIN_ACTIVE.swap(true, std::sync::atomic::Ordering::SeqCst)
                                                {
                                                    let _ = gui_tx_clone.send(GuiEvent::SessionExpired(
                                                        "Không thể gửi GIF vì phiên zpw_sek đã hết hạn"
                                                            .into(),
                                                    ));
                                                    if let Some(tx) = WORKER_TX.get() {
                                                        let _ = tx.send(WorkerCmd::RequestQr);
                                                    }
                                                }
                                            }
                                        }
                                        ctx_clone.request_repaint();
                                    }
                                }
                            });
                        }
                        WorkerCmd::FetchZInstantCard {
                            msg_id,
                            url,
                            base_card,
                        } => {
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let fetched = if crate::chat::is_allowed_zinstant_url(&url) {
                                    fetch_and_parse_zinstant_card(&url, &base_card).await
                                } else {
                                    None
                                };
                                if let Some(card) = fetched {
                                    let uin = crate::account_manager::active_uin();
                                    let db_path = crate::store::db_path_for_account(&uin);
                                    let msg_id_db = msg_id.clone();
                                    let card_db = card.clone();
                                    let _ = tokio::task::spawn_blocking(move || {
                                        if let Ok(store) = crate::store::MessageStore::open(&db_path) {
                                            let _ = store.update_message_oa_card(&msg_id_db, &card_db);
                                        }
                                    })
                                    .await;
                                    let _ = gui_tx_clone.send(GuiEvent::ZInstantCardLoaded {
                                        msg_id,
                                        card,
                                    });
                                } else {
                                    let _ = gui_tx_clone.send(GuiEvent::StickerImageFailed {
                                        key: format!("zinst_{msg_id}"),
                                        permanent: false,
                                    });
                                }
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::FetchBackupImage { scope, key, media_id } => {
                            let tx = gui_tx.clone();
                            let ctx = egui_ctx.clone();
                            let admission = backup_image_sem.clone();
                            tokio::spawn(async move {
                                let result = if !scope.is_current() {
                                    Err(BackupImageError::Stale)
                                } else if let Ok(permit) = admission.acquire_owned().await {
                                    let task_scope = scope.clone();
                                    let max_dim = ctx.input(|i| i.max_texture_side)
                                        .min(target_decode_max_dim(&key) as usize) as u32;
                                    tokio::task::spawn_blocking(move || {
                                        if !task_scope.is_current() {
                                            return Err(BackupImageError::Stale);
                                        }
                                        let image = load_backup_image(&task_scope.account_id, &media_id, max_dim)?;
                                        Ok((image, permit))
                                    }).await.unwrap_or(Err(BackupImageError::Transient))
                                } else {
                                    Err(BackupImageError::Transient)
                                };
                                let _ = tx.send(GuiEvent::BackupImageFetched { scope, key, result });
                                ctx.request_repaint();
                            });
                        }
                        WorkerCmd::FetchStickerImage { key, url } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            let decode_sem = media_decode_sem.clone();
                            let fetch_sem = media_fetch_sem.clone();
                            if key.starts_with("stk_99901_") {
                                if let Some(sid) = key
                                    .strip_prefix("stk_99901_")
                                    .and_then(|s| s.parse::<u64>().ok())
                                {
                                    if let Some((_lbl, png_bytes, _gif)) = get_ami_fat_cat_gif(sid)
                                    {
                                        if let Ok(dyn_img) = image::load_from_memory(png_bytes) {
                                            let rgba = dyn_img.to_rgba8();
                                            let size =
                                                [rgba.width() as usize, rgba.height() as usize];
                                            let pixels = rgba.as_flat_samples();
                                            let color_img =
                                                egui::ColorImage::from_rgba_unmultiplied(
                                                    size,
                                                    pixels.as_slice(),
                                                );
                                            let _ = gui_tx.send(GuiEvent::StickerImageReady {
                                                key,
                                                image: color_img,
                                            });
                                            egui_ctx.request_repaint();
                                        }
                                        continue;
                                    }
                                }
                            }
                            tokio::spawn(async move {
                                let cache_dir = if key.starts_with("hd_") {
                                    crate::storage_manager::ensure_media_category_dir(
                                        &crate::account_manager::active_uin(),
                                        crate::storage_manager::MediaCategory::Photos,
                                    )
                                } else {
                                    crate::account_manager::ensure_media_cache_dir()
                                };
                                let cache_path = cache_dir.join(format!("{key}.png"));
                                let provenance_path = cache_provenance_path(&cache_path);
                                let recorded_url = std::fs::read_to_string(&provenance_path)
                                    .ok()
                                    .map(|u| u.trim().to_string())
                                    .filter(|u| !u.is_empty());
                                let refresh_cached = key.starts_with("avt_")
                                    && cached_avatar_source_is_stale(
                                        recorded_url.as_deref(),
                                        &url,
                                    );
                                let cached_disk = if refresh_cached {
                                    None
                                } else {
                                    std::fs::read(&cache_path).ok()
                                };
                                let had_cached_disk = cached_disk.is_some();

                                let (bytes_opt, from_network, permanent_fail, decode_hint) =
                                    if let Some(disk_bytes) = cached_disk {
                                        (Some(disk_bytes), false, false, url.clone())
                                    } else if url.starts_with("local://") {
                                        let cap = image_fetch_byte_cap(&key);
                                        let allowed_path = allowed_local_media_path(&url);
                                        let denied = allowed_path.is_none();
                                        let local_body = allowed_path.and_then(|path| {
                                            let meta = std::fs::metadata(&path).ok()?;
                                            if !meta.is_file() || meta.len() > cap as u64 {
                                                return None;
                                            }
                                            std::fs::read(&path).ok()
                                        });
                                        (local_body, false, denied, url.clone())
                                    } else if (url.starts_with("http://")
                                        || url.starts_with("https://"))
                                        && !crate::chat::is_safe_external_image_url(&url)
                                    {
                                        (None, false, true, url.clone())
                                    } else if !url.starts_with("http://")
                                        && !url.starts_with("https://")
                                    {
                                        (None, false, true, url.clone())
                                    } else {
                                        let Ok(_fetch_permit) = fetch_sem.acquire_owned().await else {
                                            return;
                                        };
                                        let client = {
                                            let session_snapshot = session_clone.lock().await.clone();
                                            match image_fetch_client(&session_snapshot) {
                                                Some(client) => client,
                                                None => {
                                                    let _ = gui_tx_clone.send(
                                                        GuiEvent::StickerImageFailed {
                                                            key,
                                                            permanent: false,
                                                        },
                                                    );
                                                    ctx_clone.request_repaint();
                                                    return;
                                                }
                                            }
                                        };
                                        let fetch_url = crate::store::jxl_to_jpg_url(&url);
                                        let photo_preview = key.starts_with("thumb_");
                                        let log_response = |status: reqwest::StatusCode| {
                                            if photo_preview {
                                                crate::logger::log_sync(&format!(
                                                    "image preview request failed: HTTP {}",
                                                    status.as_u16()
                                                ));
                                            }
                                        };
                                        let mut permanent = false;
                                        let mut hint = fetch_url.clone();
                                        let cap = image_fetch_byte_cap(&key);
                                        let first =
                                            fetch_image_redirect_validated_bounded(&client, &fetch_url, cap)
                                                .await;
                                        let mut body = first.body;
                                        if first.blocked {
                                            permanent = true;
                                        } else if body.is_none() {
                                            if first.timed_out && photo_preview {
                                                crate::logger::log_sync(
                                                    "image preview request timed out",
                                                );
                                            } else if first.status.is_none() && photo_preview {
                                                crate::logger::log_sync(
                                                    "image preview request failed before HTTP response",
                                                );
                                            }
                                            if let Some(status) = first.status {
                                                if !status.is_success() {
                                                    log_response(status);
                                                    if matches!(status.as_u16(), 403 | 404 | 410) {
                                                        permanent = true;
                                                    }
                                                }
                                            }
                                        }
                                        if body.is_none() && fetch_url != url && !first.blocked {
                                            hint = url.clone();
                                            let second =
                                                fetch_image_redirect_validated_bounded(&client, &url, cap)
                                                    .await;
                                            if second.blocked {
                                                permanent = true;
                                            } else {
                                                body = second.body;
                                                if body.is_some() {
                                                    permanent = false;
                                                } else if let Some(status) = second.status {
                                                    log_response(status);
                                                    if !matches!(status.as_u16(), 403 | 404 | 410) {
                                                        permanent = false;
                                                    }
                                                } else {
                                                    permanent = false;
                                                }
                                            }
                                        }
                                        (body, true, permanent, hint)
                                    };
                                let Some(bytes) = bytes_opt else {
                                    let _ = gui_tx_clone.send(GuiEvent::StickerImageFailed {
                                        key,
                                        permanent: permanent_fail,
                                    });
                                    ctx_clone.request_repaint();
                                    return;
                                };

                                let Ok(_decode_permit) = decode_sem.acquire_owned().await else {
                                    let _ = gui_tx_clone.send(GuiEvent::StickerImageFailed {
                                        key,
                                        permanent: false,
                                    });
                                    ctx_clone.request_repaint();
                                    return;
                                };
                                let fail_tx = gui_tx_clone.clone();
                                let fail_ctx = ctx_clone.clone();
                                let fail_key = key.clone();
                                let join_res = tokio::task::spawn_blocking(move || {
                                    let _permit_guard = _decode_permit;
                                    let is_svg = bytes.len() >= 5
                                        && (bytes.starts_with(b"<svg")
                                            || bytes.starts_with(b"<?xml")
                                            || bytes.windows(5).any(|w| w == b"<svg "));
                                    if is_svg {
                                        // SVG không decode được bằng image crate: fail vĩnh viễn,
                                        // không xoá cache, bubble hiển thị link fallback (#5508).
                                        let _ = gui_tx_clone.send(GuiEvent::StickerImageFailed {
                                            key,
                                            permanent: true,
                                        });
                                        ctx_clone.request_repaint();
                                        return;
                                    }
                                    let decoded = decode_image_with_fallback(
                                        &bytes,
                                        &decode_hint,
                                        STICKER_IMAGE_DECODE_MAX_DIM,
                                    );
                                    let Some((mut dyn_img, transcoded_png)) = decoded else {
                                        if key.starts_with("thumb_") {
                                            crate::logger::log_sync("image preview decode failed");
                                        }
                                        if !from_network {
                                            // Corrupt cache entry: drop it so the next request refetches.
                                            let _ = std::fs::remove_file(&cache_path);
                                        }
                                        let _ = gui_tx_clone.send(GuiEvent::StickerImageFailed {
                                            key,
                                            permanent: false,
                                        });
                                        ctx_clone.request_repaint();
                                        return;
                                    };
                                    let current_provenance = std::fs::read_to_string(&provenance_path)
                                        .ok()
                                        .map(|u| u.trim().to_string())
                                        .filter(|u| !u.is_empty());
                                    if provenance_blocks_install(
                                        current_provenance.as_deref(),
                                        &url,
                                    ) {
                                        let _ = gui_tx_clone.send(GuiEvent::StickerImageFailed {
                                            key,
                                            permanent: false,
                                        });
                                        ctx_clone.request_repaint();
                                        return;
                                    }
                                    if from_network {
                                        let to_cache = transcoded_png.as_deref().unwrap_or(&bytes);
                                        let _ = std::fs::write(&cache_path, to_cache);
                                        if key.starts_with("avt_") && url.starts_with("http") {
                                            let _ = std::fs::write(&provenance_path, &url);
                                        }
                                    } else if had_cached_disk
                                        && recorded_url.is_none()
                                        && url.starts_with("http")
                                    {
                                        let _ = std::fs::write(&provenance_path, &url);
                                    }
                                    let max_dim = target_decode_max_dim(&key);
                                    if !key.starts_with("ava_")
                                        && (dyn_img.width() > max_dim || dyn_img.height() > max_dim)
                                    {
                                        dyn_img = dyn_img.thumbnail(max_dim, max_dim);
                                    }
                                    {
                                        let mut rgba = dyn_img.to_rgba8();
                                        // Apply smooth anti-aliased circular alpha mask for avatar textures (`ava_*`)
                                        if key.starts_with("ava_") {
                                            let side = rgba.width().min(rgba.height()).clamp(32, 160);
                                            let x0 = (rgba.width() - side) / 2;
                                            let y0 = (rgba.height() - side) / 2;
                                            let cropped = image::imageops::crop_imm(
                                                &rgba, x0, y0, side, side,
                                            )
                                            .to_image();
                                            rgba = if side > 128 {
                                                image::imageops::resize(
                                                    &cropped,
                                                    128,
                                                    128,
                                                    image::imageops::FilterType::Triangle,
                                                )
                                            } else {
                                                cropped
                                            };
                                            let w = rgba.width() as f32;
                                            let h = rgba.height() as f32;
                                            let cx = (w - 1.0) * 0.5;
                                            let cy = (h - 1.0) * 0.5;
                                            let r = w.min(h) * 0.5;
                                            for (x, y, px) in rgba.enumerate_pixels_mut() {
                                                let dx = x as f32 - cx;
                                                let dy = y as f32 - cy;
                                                let dist = (dx * dx + dy * dy).sqrt();
                                                if dist > r {
                                                    px[3] = 0;
                                                } else if dist > r - 1.4 {
                                                    let cov = ((r - dist) / 1.4).clamp(0.0, 1.0);
                                                    px[3] = (px[3] as f32 * cov) as u8;
                                                }
                                            }
                                        }
                                        let size =
                                            [rgba.width() as usize, rgba.height() as usize];
                                        let pixels = rgba.as_flat_samples();
                                        let color_img = egui::ColorImage::from_rgba_unmultiplied(
                                            size,
                                            pixels.as_slice(),
                                        );
                                        let anim_key = key.clone();
                                        let _ = gui_tx_clone.send(GuiEvent::StickerImageReady {
                                            key,
                                            image: color_img,
                                        });
                                        ctx_clone.request_repaint();
                                        if anim_key.starts_with("thumb_") {
                                            if let Some((frames, delays)) =
                                                decode_animation_frames(&bytes)
                                            {
                                                crate::gui::messages::register_animation(
                                                    anim_key.clone(),
                                                    &delays,
                                                );
                                                for (idx, frame) in
                                                    frames.into_iter().enumerate()
                                                {
                                                    let _ = gui_tx_clone.send(
                                                        GuiEvent::StickerImageReady {
                                                            key: format!(
                                                                "{anim_key}#a{}",
                                                                idx + 1
                                                            ),
                                                            image: frame,
                                                        },
                                                    );
                                                }
                                                ctx_clone.request_repaint();
                                            }
                                        }
                                    }
                                })
                                .await;
                                if join_res.is_err() {
                                    let _ = fail_tx.send(GuiEvent::StickerImageFailed {
                                        key: fail_key,
                                        permanent: false,
                                    });
                                    fail_ctx.request_repaint();
                                }
                            });
                        }
                        WorkerCmd::FetchMapPreview {
                            key,
                            lat,
                            lon,
                            zoom,
                            width,
                            height,
                        } => {
                            let client_opt = map_http_client.clone();
                            let sem = map_tile_sem.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let Some(client) = client_opt else {
                                    let _ = gui_tx_clone.send(GuiEvent::MapImageFailed {
                                        key,
                                        error: "Không thể khởi tạo kết nối bản đồ".to_string(),
                                    });
                                    ctx_clone.request_repaint();
                                    return;
                                };
                                let Ok(_permit) = sem.acquire_owned().await else {
                                    let _ = gui_tx_clone.send(GuiEvent::MapImageFailed {
                                        key,
                                        error: "Hàng đợi tải bản đồ đã đóng".to_string(),
                                    });
                                    ctx_clone.request_repaint();
                                    return;
                                };
                                let cache_dir =
                                    crate::storage_manager::cache_root().join("map_tiles");
                                match crate::location::fetch_and_stitch_map_preview(
                                    &client,
                                    crate::endpoints::OSM_TILE_BASE,
                                    crate::location::MapPreviewRequest {
                                        lat,
                                        lon,
                                        zoom,
                                        width,
                                        height,
                                    },
                                    Some(cache_dir.as_path()),
                                )
                                .await
                                {
                                    Ok(rgba) => {
                                        let size =
                                            [rgba.width() as usize, rgba.height() as usize];
                                        let pixels = rgba.as_flat_samples();
                                        let color_img = egui::ColorImage::from_rgba_unmultiplied(
                                            size,
                                            pixels.as_slice(),
                                        );
                                        let _ = gui_tx_clone.send(GuiEvent::MapImageReady {
                                            key,
                                            image: color_img,
                                        });
                                    }
                                    Err(err) => {
                                        let msg = match err {
                                            crate::media_resources::MediaError::Timeout => {
                                                "Hết thời gian tải bản đồ"
                                            }
                                            crate::media_resources::MediaError::Http(429) => {
                                                "Máy chủ bản đồ tạm giới hạn truy cập"
                                            }
                                            crate::media_resources::MediaError::Decoder => {
                                                "Dữ liệu ảnh bản đồ không hợp lệ"
                                            }
                                            _ => "Không thể tải bản đồ (ngoại tuyến)",
                                        };
                                        let _ = gui_tx_clone.send(GuiEvent::MapImageFailed {
                                            key,
                                            error: msg.to_string(),
                                        });
                                    }
                                }
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::FetchStickerStore => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                match crate::chat::fetch_sticker_store_packs(&s).await {
                                    Ok(packs) => {
                                        let _ = gui_tx_clone
                                            .send(GuiEvent::StickerStoreLoaded(packs));
                                    }
                                    Err(e) => {
                                        crate::logger::log_error(
                                            "gui::fetch_sticker_store",
                                            &e.to_string(),
                                        );
                                        let _ = gui_tx_clone
                                            .send(GuiEvent::StickerStoreLoaded(Vec::new()));
                                        let _ = gui_tx_clone.send(GuiEvent::StatusUpdate(format!(
                                            "Không tải được kho nhãn dán: {e}"
                                        )));
                                    }
                                }
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::FetchStickerPack { cate_id, name } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                match crate::chat::fetch_sticker_pack_items(&s, cate_id, &name)
                                    .await
                                {
                                    Ok(items) => {
                                        let _ = gui_tx_clone.send(
                                            GuiEvent::StickerPackItemsLoaded {
                                                cate_id,
                                                name,
                                                items,
                                            },
                                        );
                                    }
                                    Err(e) => {
                                        crate::logger::log_error(
                                            "gui::fetch_sticker_pack",
                                            &e.to_string(),
                                        );
                                        let _ = gui_tx_clone.send(
                                            GuiEvent::StickerPackItemsLoaded {
                                                cate_id,
                                                name: name.clone(),
                                                items: Vec::new(),
                                            },
                                        );
                                        let _ = gui_tx_clone.send(GuiEvent::StatusUpdate(format!(
                                            "Không tải được bộ nhãn \"{name}\": {e}"
                                        )));
                                    }
                                }
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::SearchMessages { query, generation } => {
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let uin = crate::account_manager::active_uin();
                                let hits = tokio::task::spawn_blocking(move || {
                                    search_stored_messages(&uin, &query, 25)
                                })
                                .await
                                .unwrap_or_default();
                                let _ = gui_tx_clone
                                    .send(GuiEvent::MessageSearchResults { generation, hits });
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::SearchStickers { keyword } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                match crate::chat::search_stickers_by_keyword(&s, &keyword).await {
                                    Ok(items) => {
                                        let missing = preload_disk_sticker_thumbnails(
                                            &items,
                                            &gui_tx_clone,
                                            24,
                                        );
                                        let _ = gui_tx_clone.send(GuiEvent::StickerSearchResults {
                                            keyword,
                                            items,
                                        });
                                        ctx_clone.request_repaint();
                                        if let Some(client) = image_fetch_client(&s) {
                                            prefetch_missing_sticker_thumbnails(
                                                &client,
                                                missing,
                                                &gui_tx_clone,
                                                &ctx_clone,
                                            )
                                            .await;
                                        }
                                    }
                                    Err(e) => {
                                        crate::logger::log_error(
                                            "gui::search_stickers",
                                            &e.to_string(),
                                        );
                                        let _ = gui_tx_clone.send(GuiEvent::StickerSearchResults {
                                            keyword,
                                            items: Vec::new(),
                                        });
                                        ctx_clone.request_repaint();
                                    }
                                }
                            });
                        }
                        WorkerCmd::SearchGifs { keyword, offset } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                let items = match crate::chat::search_gifs_keyword(&s, &keyword, offset).await {
                                    Ok(items) => items,
                                    Err(e) => {
                                        crate::logger::log_error(
                                            "gui::search_gifs",
                                            &e.to_string(),
                                        );
                                        Vec::new()
                                    }
                                };
                                let _ = gui_tx_clone.send(GuiEvent::GifSearchResults {
                                    keyword,
                                    offset,
                                    items,
                                });
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::FetchGifTrending { offset } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                let items = match crate::chat::fetch_gif_trending(&s, offset).await {
                                    Ok(items) => items,
                                    Err(e) => {
                                        crate::logger::log_error(
                                            "gui::fetch_gif_trending",
                                            &e.to_string(),
                                        );
                                        Vec::new()
                                    }
                                };
                                let _ = gui_tx_clone.send(GuiEvent::GifTrendingLoaded {
                                    offset,
                                    items,
                                });
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::SuggestComposerStickers { keyword } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                let items = crate::chat::search_stickers_by_keyword(&s, &keyword)
                                    .await
                                    .unwrap_or_default();
                                let missing =
                                    preload_disk_sticker_thumbnails(&items, &gui_tx_clone, 16);
                                let _ =
                                    gui_tx_clone.send(GuiEvent::ComposerStickerSuggestions {
                                        keyword,
                                        items,
                                    });
                                ctx_clone.request_repaint();
                                if let Some(client) = image_fetch_client(&s) {
                                    prefetch_missing_sticker_thumbnails(
                                        &client,
                                        missing,
                                        &gui_tx_clone,
                                        &ctx_clone,
                                    )
                                    .await;
                                }
                            });
                        }
                        WorkerCmd::ParseLinkPreview { url } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                if let Ok(meta) = crate::chat::parse_link_metadata(&s, &url).await {
                                    let _ = gui_tx_clone.send(GuiEvent::LinkPreviewReady(meta));
                                    ctx_clone.request_repaint();
                                }
                            });
                        }
                        WorkerCmd::TranslateMessage {
                            thread_id,
                            msg_id,
                            text,
                            target_lang,
                            source_lang,
                            generation,
                        } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                let target_norm = target_lang.trim();
                                let target_norm = if target_norm.is_empty() { "vi" } else { target_norm };
                                let manual_src = {
                                    let m = source_lang.trim();
                                    if m.is_empty() || m.eq_ignore_ascii_case("auto") {
                                        None
                                    } else {
                                        Some(m.to_ascii_lowercase())
                                    }
                                };
                                // Tách 2 nhánh để tránh Box::leak lifetime: manual dùng
                                // String sở hữu riêng, auto dùng &'static từ heuristic.
                                let send_result = if let Some(m) = manual_src {
                                    if m.eq_ignore_ascii_case(target_norm) {
                                        let _ = gui_tx_clone.send(GuiEvent::MessageTranslated {
                                            thread_id: thread_id.clone(),
                                            msg_id: msg_id.clone(),
                                            result: Err(
                                                "Tin nhắn đã đúng ngôn ngữ đích, không cần dịch"
                                                    .to_string(),
                                            ),
                                            generation,
                                        });
                                        ctx_clone.request_repaint();
                                        return;
                                    }
                                    crate::chat::translate_via_mymemory(&s.http, &text, &m, target_norm).await
                                } else {
                                    let Some(source) = crate::chat::translate_source_for_target(&text, target_norm)
                                    else {
                                        let _ = gui_tx_clone.send(GuiEvent::MessageTranslated {
                                            thread_id: thread_id.clone(),
                                            msg_id: msg_id.clone(),
                                            result: Err(
                                                "Tin nhắn đã đúng ngôn ngữ đích (hoặc quá ngắn), không cần dịch"
                                                    .to_string(),
                                            ),
                                            generation,
                                        });
                                        ctx_clone.request_repaint();
                                        return;
                                    };
                                    if source.eq_ignore_ascii_case(target_norm) {
                                        let _ = gui_tx_clone.send(GuiEvent::MessageTranslated {
                                            thread_id: thread_id.clone(),
                                            msg_id: msg_id.clone(),
                                            result: Err(
                                                "Tin nhắn đã đúng ngôn ngữ đích, không cần dịch"
                                                    .to_string(),
                                            ),
                                            generation,
                                        });
                                        ctx_clone.request_repaint();
                                        return;
                                    }
                                    crate::chat::translate_via_mymemory(&s.http, &text, source, target_norm).await
                                };
                                match send_result {
                                    Ok(translated) => {
                                        let _ = gui_tx_clone.send(GuiEvent::MessageTranslated {
                                            thread_id,
                                            msg_id,
                                            result: Ok(translated),
                                            generation,
                                        });
                                    }
                                    Err(e) => {
                                        let _ = gui_tx_clone.send(GuiEvent::MessageTranslated {
                                            thread_id,
                                            msg_id,
                                            result: Err(format!("⚠️ Lỗi dịch: {e}")),
                                            generation,
                                        });
                                    }
                                }
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::PickAttachments { mode } => {
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::task::spawn_blocking(move || {
                                let Some(paths) = super::attachments::pick_attachments(mode) else {
                                    return;
                                };
                                let batch = super::attachments::prepare_batch(paths);
                                let _ = gui_tx_clone.send(GuiEvent::AttachmentsPrepared(batch));
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::PrepareAttachments { paths } => {
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::task::spawn_blocking(move || {
                                let batch = super::attachments::prepare_batch(paths);
                                let _ = gui_tx_clone.send(GuiEvent::AttachmentsPrepared(batch));
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::SendAttachments {
                            to_id,
                            is_group,
                            items,
                            caption,
                            original_hd,
                        } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let media_uin = session_clone
                                    .lock()
                                    .await
                                    .login
                                    .as_ref()
                                    .map(|l| l.uin.clone())
                                    .unwrap_or_default();
                                let media_db = outbox_db(&media_uin);
                                let attachment_ref = items
                                    .iter()
                                    .map(|p| p.path.to_string_lossy().to_string())
                                    .collect::<Vec<_>>()
                                    .join("\n");
                                let batch_cli = crate::chat::next_client_message_id().to_string();
                                if let Some(db) = &media_db {
                                    let row = crate::store::PendingSend {
                                        thread_id: to_id.clone(),
                                        kind: crate::store::PendingSendKind::Media,
                                        text: caption.clone(),
                                        attachment_ref,
                                        cli_msg_id: batch_cli.clone(),
                                        is_group,
                                        ..Default::default()
                                    };
                                    let _ = outbox_store(db.clone(), move |store| {
                                        store.queue_pending_send_sending(&row)
                                    })
                                    .await;
                                }
                                let mut first_error: Option<String> = None;
                                let items = super::attachments::album_send_order_for(items);
                                let (accepted, rejected) = super::attachments::preflight_paths(
                                    items.iter().map(|it| it.path.clone()).collect(),
                                );
                                for item in rejected {
                                    let _ = gui_tx_clone.send(GuiEvent::SendFailed {
                                        thread_id: to_id.clone(),
                                        text: String::new(),
                                        error: item.toast_vi(),
                                        client_message_id: None,
                                    });
                                }
                                if accepted.is_empty() {
                                    ctx_clone.request_repaint();
                                    return;
                                }
                                let accepted: std::collections::HashSet<_> =
                                    accepted.into_iter().collect();
                                let items: Vec<_> = items
                                    .into_iter()
                                    .filter(|it| accepted.contains(&it.path))
                                    .collect();
                                let total = items.len();
                                // Two or more still photos go out as one album; GIFs, videos
                                // and files are sent standalone (same split as Zalo Web).
                                let album_slots = super::attachments::plan_album_slots_for(&items);
                                // Only photo sends carry a description; for a queue without
                                // photos the caption goes out as its own text message.
                                let caption_idx = items.iter().position(|it| {
                                    matches!(
                                        super::attachments::effective_send_kind(&it.path, it.kind),
                                        crate::chat::SendKind::Photo | crate::chat::SendKind::Video
                                    )
                                });
                                let album_id = std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .map(|d| d.as_millis())
                                    .unwrap_or(0)
                                    .to_string();
                                let batch_paths: Vec<_> =
                                    items.iter().map(|it| it.path.clone()).collect();
                                let batch = super::attachments::begin_upload_batch(&batch_paths);
                                let generation = batch.generation;
                                let cancel = batch.cancel;
                                // Sequential on purpose: concurrent uploads reorder the
                                // resulting messages in the conversation.
                                for (idx, item) in items.into_iter().enumerate() {
                                    if cancel.load(std::sync::atomic::Ordering::SeqCst) {
                                        let _ = gui_tx_clone.send(GuiEvent::StatusUpdate(
                                            "⏹ Đã hủy gửi các tệp còn lại.".into(),
                                        ));
                                        break;
                                    }
                                    let fname = item
                                        .path
                                        .file_name()
                                        .and_then(|n| n.to_str())
                                        .unwrap_or("tập tin")
                                        .to_string();
                                    let progress = if total > 1 {
                                        format!(" ({}/{total})", idx + 1)
                                    } else {
                                        String::new()
                                    };
                                    let _ = gui_tx_clone.send(GuiEvent::StatusUpdate(format!(
                                        "⏳ Đang tải lên và gửi '{fname}'{progress}…"
                                    )));
                                    ctx_clone.request_repaint();

                                    let item_caption =
                                        if Some(idx) == caption_idx { caption.as_str() } else { "" };
                                    let mut send_item = item.clone();
                                    let mut compressed = None;
                                    if !original_hd
                                        && super::attachments::effective_send_kind(
                                            &item.path,
                                            item.kind,
                                        ) == crate::chat::SendKind::Photo
                                    {
                                        let source = item.path.clone();
                                        let item_id = item.id;
                                        if let Ok(Some((tmp, before, after))) =
                                            tokio::task::spawn_blocking(move || {
                                                super::attachments::recompress_non_hd(
                                                    &source, item_id,
                                                )
                                            })
                                            .await
                                        {
                                            send_item.path = tmp;
                                            compressed = Some((before, after));
                                        }
                                    }
                                    let s = session_clone.lock().await.clone();
                                    let layout = album_slots[idx].map(|(slot, of)| {
                                        crate::chat::MediaGroupLayout::new(album_id.clone(), slot, of)
                                    });
                                    let monitor = crate::chat::UploadMonitor::new(
                                        cancel.clone(),
                                        {
                                            let gui_tx = gui_tx_clone.clone();
                                            let ctx = ctx_clone.clone();
                                            let fname = fname.clone();
                                            move |p: crate::chat::UploadChunkProgress| {
                                                super::attachments::report_upload_chunk(
                                                    generation, idx, p,
                                                );
                                                if let Some(progress) =
                                                    super::attachments::upload_progress()
                                                {
                                                    let _ = gui_tx.send(
                                                        GuiEvent::UploadProgress { progress },
                                                    );
                                                }
                                                let percent = (p.done_chunks * 100)
                                                    .checked_div(p.total_chunks)
                                                    .unwrap_or(0);
                                                let _ = gui_tx.send(GuiEvent::StatusUpdate(
                                                    format!(
                                                        "⏳ Đang tải lên '{fname}' {percent}%…"
                                                    ),
                                                ));
                                                ctx.request_repaint();
                                            }
                                        },
                                    );
                                    let result = crate::chat::send_attachment_item(
                                        &s,
                                        &to_id,
                                        is_group,
                                        &send_item,
                                        item_caption,
                                        original_hd,
                                        layout.as_ref(),
                                        Some(&monitor as &dyn crate::chat::UploadProgress),
                                    )
                                    .await;
                                    if send_item.path != item.path {
                                        let temp = send_item.path.clone();
                                        let _ = tokio::task::spawn_blocking(move || {
                                            std::fs::remove_file(temp)
                                        })
                                        .await;
                                    }
                                    match result {
                                        Ok((_resp, mut cm)) => {
                                            super::attachments::finish_upload_file(
                                                generation,
                                                idx,
                                                super::attachments::UploadFileState::Sent,
                                            );
                                            if let Some(progress) =
                                                super::attachments::upload_progress()
                                            {
                                                let _ = gui_tx_clone.send(
                                                    GuiEvent::UploadProgress { progress },
                                                );
                                            }
                                            if let Some((before, after)) = compressed {
                                                cm.link_title = Some(fname.clone());
                                                if cm.link_desc.is_none() {
                                                    cm.link_desc = Some(format!(
                                                        "nén {} → {}",
                                                        crate::chat::format_file_size(before),
                                                        crate::chat::format_file_size(after)
                                                    ));
                                                }
                                            }
                                            let _ = gui_tx_clone.send(GuiEvent::AttachmentSent {
                                                thread_id: to_id.clone(),
                                                msg: cm,
                                            });
                                        }
                                        Err(e) => {
                                            if e.downcast_ref::<crate::chat::UploadCancelled>()
                                                .is_some()
                                            {
                                                super::attachments::finish_upload_file(
                                                    generation,
                                                    idx,
                                                    super::attachments::UploadFileState::Cancelled,
                                                );
                                                if let Some(progress) =
                                                    super::attachments::upload_progress()
                                                {
                                                    let _ = gui_tx_clone.send(
                                                        GuiEvent::UploadProgress { progress },
                                                    );
                                                }
                                                let _ = gui_tx_clone.send(GuiEvent::StatusUpdate(
                                                    format!("⏹ Đã hủy gửi '{fname}'."),
                                                ));
                                                break;
                                            }
                                            super::attachments::finish_upload_file(
                                                generation,
                                                idx,
                                                super::attachments::UploadFileState::Failed,
                                            );
                                            if let Some(progress) =
                                                super::attachments::upload_progress()
                                            {
                                                let _ = gui_tx_clone.send(
                                                    GuiEvent::UploadProgress { progress },
                                                );
                                            }
                                            let err_s = e.to_string();
                                            crate::logger::log_error("gui::send_attachment", &err_s);
                                            first_error.get_or_insert_with(|| err_s.clone());
                                            let _ = gui_tx_clone.send(GuiEvent::SendFailed {
                                                thread_id: to_id.clone(),
                                                text: item_caption.to_string(),
                                                error: format!("Lỗi gửi '{fname}': {err_s}"),
                                                client_message_id: Some(batch_cli.clone()),
                                            });
                                        }
                                    }
                                    ctx_clone.request_repaint();
                                }
                                let cancelled =
                                    cancel.load(std::sync::atomic::Ordering::SeqCst);
                                super::attachments::finish_upload_batch(generation, cancelled);
                                if let Some(progress) =
                                    super::attachments::upload_progress()
                                {
                                    let _ = gui_tx_clone
                                        .send(GuiEvent::UploadProgress { progress });
                                }
                                if !cancelled && caption_idx.is_none() && !caption.trim().is_empty() {
                                    let s = session_clone.lock().await.clone();
                                    let client_id = crate::chat::next_client_message_id();
                                    let res = if is_group {
                                        crate::chat::send_group_message_with_client_id(
                                            &s, &to_id, &caption, client_id,
                                        )
                                        .await
                                    } else {
                                        crate::chat::send_message_with_client_id(
                                            &s, &to_id, &caption, client_id,
                                        )
                                        .await
                                    };
                                    match res {
                                        Ok(resp) => {
                                            let _ = gui_tx_clone.send(GuiEvent::MessageSent {
                                                client_message_id: client_id.to_string(),
                                                thread_id: to_id,
                                                text: caption,
                                                msg_id: extract_msg_id(&resp),
                                            });
                                        }
                                        Err(e) => {
                                            let err_s = e.to_string();
                                            crate::logger::log_error("gui::send_caption", &err_s);
                                            first_error.get_or_insert_with(|| err_s.clone());
                                            let _ = gui_tx_clone.send(GuiEvent::SendFailed {
                                                thread_id: to_id,
                                                text: caption,
                                                error: err_s,
                                                client_message_id: Some(client_id.to_string()),
                                            });
                                        }
                                    }
                                    ctx_clone.request_repaint();
                                }
                                if let Some(db) = &media_db {
                                    match first_error {
                                        Some(err) => {
                                            let cli = batch_cli.clone();
                                            let _ = outbox_store(db.clone(), move |store| {
                                                store.mark_pending_send_failed(&cli, &err)
                                            })
                                            .await;
                                        }
                                        None => {
                                            let cli = batch_cli.clone();
                                            let _ = outbox_store(db.clone(), move |store| {
                                                store.clear_pending_send(&cli)
                                            })
                                            .await;
                                        }
                                    }
                                }
                            });
                        }
                        WorkerCmd::CancelUploads => {
                            super::attachments::request_upload_cancel();
                            let _ = gui_tx.send(GuiEvent::StatusUpdate(
                                "⏹ Đang hủy gửi tệp…".into(),
                            ));
                            egui_ctx.request_repaint();
                        }
                        WorkerCmd::TriggerScreenshot => {
                            if cancel_screenshot_watch() {
                                egui_ctx.request_repaint();
                            } else {
                                let gui_tx_clone = gui_tx.clone();
                                let ctx_clone = egui_ctx.clone();
                                tokio::task::spawn_blocking(move || {
                                    capture_screen_interactive(gui_tx_clone, ctx_clone);
                                });
                            }
                        }
                        WorkerCmd::SendVoice {
                            to_id,
                            is_group,
                            voice_path,
                            voice_dir,
                            mime,
                            duration_secs,
                        } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                // Dọn file + dir tạm đúng cả khi gửi xong lẫn khi lỗi:
                                // không để lại bản ghi âm riêng tư trong thư mục chia sẻ.
                                let cleanup = || {
                                    let _ = std::fs::remove_file(&voice_path);
                                    if let Some(d) = voice_dir.as_ref() {
                                        let _ = std::fs::remove_dir(d);
                                    }
                                };
                                let _ = gui_tx_clone.send(GuiEvent::StatusUpdate(
                                    "⏳ Đang tải lên và gửi tin nhắn thoại…".into(),
                                ));
                                ctx_clone.request_repaint();
                                // send_voice_message tự đọc file voice + trả (resp, ChatMessage).
                                let s = session_clone.lock().await.clone();
                                let uin = s.login.as_ref().map(|l| l.uin.clone()).unwrap_or_default();
                                let db = outbox_db(&uin);
                                let outbox_cli = voice_outbox_client_id();
                                let row = crate::store::PendingSend {
                                    thread_id: to_id.clone(),
                                    kind: crate::store::PendingSendKind::Media,
                                    attachment_ref: voice_path.to_string_lossy().to_string(),
                                    cli_msg_id: outbox_cli.clone(),
                                    is_group,
                                    ..Default::default()
                                };
                                outbox_begin(db.as_ref(), row).await;
                                let path_clone = voice_path.clone();
                                match crate::chat::send_voice_message(
                                    &s,
                                    &to_id,
                                    is_group,
                                    &path_clone,
                                    &mime,
                                    duration_secs,
                                )
                                .await
                                {
                                    Ok((_resp, cm)) => {
                                        outbox_finish(db.as_ref(), &outbox_cli, None).await;
                                        let _ = gui_tx_clone.send(GuiEvent::AttachmentSent {
                                            thread_id: to_id,
                                            msg: cm,
                                        });
                                        cleanup();
                                    }
                                    Err(e) => {
                                        let err_s = e.to_string();
                                        crate::logger::log_error("gui::send_voice", &err_s);
                                        outbox_finish(db.as_ref(), &outbox_cli, Some(&err_s))
                                            .await;
                                        cleanup();
                                        let _ = gui_tx_clone.send(GuiEvent::SendFailed {
                                            thread_id: to_id,
                                            text: String::new(),
                                            error: format!("Lỗi gửi thoại: {err_s}"),
                                            client_message_id: Some(outbox_cli.clone()),
                                        });
                                    }
                                }
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::StartCall {
                            partner_id,
                            partner_name,
                            partner_avatar,
                            is_video,
                            is_group,
                        } => {
                            warm_camera_readiness(Some(egui_ctx.clone()));
                            let kind_label = if is_video { "Gọi video" } else { "Gọi thoại" };
                            match call_bridge.make_call(
                                &partner_id,
                                &partner_name,
                                partner_avatar.as_deref(),
                                is_video,
                                is_group,
                            ) {
                                crate::call::MakeCallOutcome::Queued => {
                                    let _ =
                                        gui_tx.send(GuiEvent::CallStateChanged("calling".into()));
                                    let status_msg = format!(
                                        "📞 Đang khởi tạo {kind_label} trực tiếp (Pure-Rust) tới {partner_name} ({partner_id})…"
                                    );
                                    let _ = gui_tx.send(GuiEvent::StatusUpdate(status_msg));
                                    egui_ctx.request_repaint();
                                }
                                crate::call::MakeCallOutcome::Busy => {
                                    let _ = gui_tx.send(GuiEvent::Toast(
                                        crate::call::CALL_IN_ANOTHER_CALL_TEXT.to_string(),
                                    ));
                                }
                                crate::call::MakeCallOutcome::Closed => {}
                            }
                        }
                        WorkerCmd::AnswerCall {
                            accept,
                            cam_start_off,
                            call_id,
                        } => {
                            warm_camera_readiness(Some(egui_ctx.clone()));
                            call_bridge.answer_call(accept, cam_start_off, &call_id);
                            egui_ctx.request_repaint();
                        }
                        WorkerCmd::SetCallMediaState {
                            is_on_mic,
                            is_on_cam,
                        } => {
                            call_bridge.set_media_state(is_on_mic, is_on_cam);
                            egui_ctx.request_repaint();
                        }
                        WorkerCmd::HoldCall { hold } => {
                            call_bridge.set_hold(hold);
                            egui_ctx.request_repaint();
                        }
                        WorkerCmd::SetCallScreenShare {
                            sharing,
                            is_on_mic,
                        } => {
                            call_bridge.set_screen_share(sharing, is_on_mic);
                            egui_ctx.request_repaint();
                        }
                        WorkerCmd::SetCallDevices {
                            mic,
                            camera,
                            speaker,
                            gain,
                            ns_enabled,
                            adapt_enabled,
                            aec_enabled,
                            agc_enabled,
                        } => {
                            crate::media::apply_call_devices(crate::media::CallDeviceSelection {
                                mic,
                                camera,
                                speaker,
                                gain,
                            });
                            crate::media::set_noise_suppression_enabled(ns_enabled);
                            crate::media::set_call_adaptation_enabled(adapt_enabled);
                            crate::media::set_call_aec_enabled(aec_enabled);
                            crate::media::set_call_agc_enabled(agc_enabled);
                            egui_ctx.request_repaint();
                        }
                        WorkerCmd::InviteGroupCallMembers { user_ids } => {
                            call_bridge.invite_group_members(user_ids);
                            egui_ctx.request_repaint();
                        }
                        WorkerCmd::EndCall => {
                            call_bridge.end_call();
                            let _ = gui_tx.send(GuiEvent::CallStateChanged("free".into()));
                            let _ = gui_tx.send(GuiEvent::StatusUpdate(
                                "Đã kết thúc cuộc gọi".into(),
                            ));
                            egui_ctx.request_repaint();
                        }
                        WorkerCmd::CheckFriendStatus { user_id } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                match crate::chat::check_friendship_or_oa(&s, &user_id).await {
                                    Ok((status, is_oa)) => {
                                        let online_opt = if is_oa {
                                            None
                                        } else {
                                            crate::chat::get_user_online_status(&s, &user_id)
                                                .await
                                                .ok()
                                        };
                                        let _ = gui_tx_clone.send(GuiEvent::FriendStatusChecked {
                                            user_id,
                                            status,
                                            online: online_opt,
                                            is_oa,
                                        });
                                        ctx_clone.request_repaint();
                                    }
                                    Err(e) => {
                                        crate::logger::log_error(
                                            "gui::check_friend_status",
                                            &format!("check_friendship_or_oa failed: {e}"),
                                        );
                                        let _ = gui_tx_clone.send(GuiEvent::Toast(format!(
                                            "Không thể kiểm tra trạng thái kết bạn: {e}"
                                        )));
                                        ctx_clone.request_repaint();
                                    }
                                }
                            });
                        }
                        WorkerCmd::AcceptFriend { user_id, user_name } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                match crate::chat::accept_friend_request(&s, &user_id).await {
                                    Ok(_) => {
                                        mark_roster_dirty();
                                        let _ = gui_tx_clone.send(GuiEvent::FriendStatusChecked {
                                            user_id: user_id.clone(),
                                            status: crate::chat::FriendshipStatus::Friend,
                                            online: None,
                                            is_oa: false,
                                        });
                                        let _ = gui_tx_clone.send(GuiEvent::Toast(format!(
                                            "Đã đồng ý kết bạn với {user_name}!"
                                        )));
                                        if let Some(tx) = WORKER_TX.get() {
                                            let _ = tx.send(WorkerCmd::CheckFriendStatus {
                                                user_id: user_id.clone(),
                                            });
                                        }
                                    }
                                    Err(e) => {
                                        let _ = gui_tx_clone.send(GuiEvent::Toast(format!(
                                            "Không thể đồng ý kết bạn với {user_name}: {e}"
                                        )));
                                    }
                                }
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::RejectFriend { user_id, user_name } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                match crate::chat::reject_friend_request(&s, &user_id).await {
                                    Ok(_) => {
                                        mark_roster_dirty();
                                        let _ = gui_tx_clone.send(GuiEvent::FriendStatusChecked {
                                            user_id: user_id.clone(),
                                            status: crate::chat::FriendshipStatus::Stranger,
                                            online: None,
                                            is_oa: false,
                                        });
                                        let _ = gui_tx_clone.send(GuiEvent::Toast(format!(
                                            "Đã từ chối lời mời kết bạn của {user_name}."
                                        )));
                                        if let Some(tx) = WORKER_TX.get() {
                                            let _ = tx.send(WorkerCmd::CheckFriendStatus {
                                                user_id: user_id.clone(),
                                            });
                                        }
                                    }
                                    Err(e) => {
                                        let _ = gui_tx_clone.send(GuiEvent::Toast(format!(
                                            "Không thể từ chối lời mời kết bạn của {user_name}: {e}"
                                        )));
                                    }
                                }
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::UndoFriend { user_id, user_name } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                match crate::chat::undo_friend_request(&s, &user_id).await {
                                    Ok(_) => {
                                        mark_roster_dirty();
                                        let _ = gui_tx_clone.send(GuiEvent::FriendStatusChecked {
                                            user_id: user_id.clone(),
                                            status: crate::chat::FriendshipStatus::Stranger,
                                            online: None,
                                            is_oa: false,
                                        });
                                        let _ = gui_tx_clone.send(GuiEvent::Toast(format!(
                                            "Đã hủy lời mời kết bạn tới {user_name}."
                                        )));
                                        if let Some(tx) = WORKER_TX.get() {
                                            let _ = tx.send(WorkerCmd::CheckFriendStatus {
                                                user_id: user_id.clone(),
                                            });
                                        }
                                    }
                                    Err(e) => {
                                        let _ = gui_tx_clone.send(GuiEvent::Toast(format!(
                                            "Không thể hủy lời mời kết bạn tới {user_name}: {e}"
                                        )));
                                    }
                                }
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::AddFriend { user_id, user_name } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                // Check if there is an incoming request we can accept directly
                                if crate::chat::accept_friend_request(&s, &user_id).await.is_ok() {
                                    mark_roster_dirty();
                                    let _ = gui_tx_clone.send(GuiEvent::FriendStatusChecked {
                                        user_id,
                                        status: crate::chat::FriendshipStatus::Friend,
                                        online: None,
                                        is_oa: false,
                                    });
                                    let _ = gui_tx_clone.send(GuiEvent::StatusUpdate(format!(
                                        "Đã đồng ý kết bạn với {user_name}! Bạn có thể gọi lại ngay."
                                    )));
                                    ctx_clone.request_repaint();
                                    return;
                                }
                                match crate::chat::send_friend_request(
                                    &s,
                                    &user_id,
                                    "Xin chào, kết bạn với mình nhé!",
                                )
                                .await
                                {
                                    Ok(_) => {
                                        mark_roster_dirty();
                                        let _ = gui_tx_clone.send(GuiEvent::FriendStatusChecked {
                                            user_id: user_id.clone(),
                                            status: crate::chat::FriendshipStatus::OutgoingPending,
                                            online: None,
                                            is_oa: false,
                                        });
                                        let _ = gui_tx_clone.send(GuiEvent::StatusUpdate(format!(
                                            "Đã gửi lời mời kết bạn tới {user_name} ({user_id})."
                                        )));
                                    }
                                    Err(e) => {
                                        let _ = gui_tx_clone.send(GuiEvent::StatusUpdate(format!(
                                            "Không thể gửi lời mời kết bạn tới {user_name}: {e}"
                                        )));
                                    }
                                }
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::LookupPhone { phone } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                match crate::chat::find_user_by_phone(&s, &phone).await {
                                    Ok(profile) => {
                                        let _ = gui_tx_clone
                                            .send(GuiEvent::PhoneLookupSuccess(profile));
                                    }
                                    Err(e) => {
                                        crate::logger::log_error(
                                            "gui::lookup_phone",
                                            &e.to_string(),
                                        );
                                        let _ = gui_tx_clone
                                            .send(GuiEvent::PhoneLookupFailed(e.to_string()));
                                    }
                                }
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::LoginPassword { phone, pass } => {
                            let session_clone = session.clone();
                            let poll_clone = poll_state.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            if let Some(task) = current_password_task.take() {
                                task.abort();
                            }
                            current_password_task = Some(tokio::spawn(async move {
                                let _ = gui_tx_clone.send(GuiEvent::StatusUpdate(
                                    "Đang xác thực tài khoản…".into(),
                                ));
                                ctx_clone.request_repaint();
                                let mut s = session_clone.lock().await;
                                match crate::login::login_by_password(&mut s, &phone, &pass, "VN")
                                    .await
                                {
                                    Ok(_) => {
                                        QR_LOGIN_ACTIVE.store(false, std::sync::atomic::Ordering::SeqCst);
                                        bump_poll_reset_epoch();
                                        if let Ok(info) = crate::login::get_login_info(&s).await {
                                            if let Some(cfg) = info.get("data") {
                                                crate::login::apply_login_config(&mut s, cfg);
                                                s.apply_server_info(cfg);
                                                // Labels the account when no profile name is known.
                                                if let Some(ref mut li) = s.login {
                                                    li.phone = crate::session::display_phone(&phone);
                                                }
                                                let _ = s.save_to_file("session.json");

                                                let uin = s
                                                    .login
                                                    .as_ref()
                                                    .map(|l| l.uin.clone())
                                                    .unwrap_or_default();
                                                crate::account_manager::set_active_uin(&uin);
                                                if crate::account_manager::is_safe_uin(&uin) {
                                                    let finalize_uin = uin.clone();
                                                    let _ = tokio::task::spawn_blocking(move || {
                                                        if let Err(error) =
                                                            crate::account_manager::finalize_interrupted_local_data_wipe(
                                                                &finalize_uin,
                                                            )
                                                        {
                                                            crate::logger::log_error(
                                                                "gui::worker::finalize_local_data_wipe",
                                                                &error.to_string(),
                                                            );
                                                        }
                                                    })
                                                    .await;
                                                }
                                                let login_epoch =
                                                    crate::account_manager::account_epoch();
                                                let login_scope =
                                                    crate::scheduler::ScheduledDispatchScope::capture();
                                                reset_archived_chat_version();
                                                crate::history_sync::reset_for_account_switch();
                                                if let Ok(mut kt) = KNOWN_THREADS.lock() {
                                                    *kt = (String::new(), 0, Vec::new());
                                                }
                                                if let Ok(mut vt) = VANISH_THREADS.lock() {
                                                    *vt = (String::new(), 0, Vec::new());
                                                }
                                                let _ = crate::account_manager::save_current_account_snapshot(&uin);
                                                let name = s
                                                    .login
                                                    .as_ref()
                                                    .map(|l| l.display_name.clone())
                                                    .unwrap_or_default();
                                                let u_ava = s
                                                    .login
                                                    .as_ref()
                                                    .map(|l| l.avatar.clone())
                                                    .filter(|a| !a.is_empty());
                                                let _ = gui_tx_clone.send(GuiEvent::LoginSuccess {
                                                    name,
                                                    uin: uin.clone(),
                                                    avatar: u_ava,
                                                });
                                                ctx_clone.request_repaint();

                                                let mut list: Vec<Thread> = Vec::new();
                                                let mut positions = ThreadPositions::from_list(&list);
                                                if let Ok(friends) =
                                                    crate::chat::get_friends(&s).await
                                                {
                                                    for ft in friends {
                                                        if let Some(idx) = positions.get(&ft.id) {
                                                            let ex = &mut list[idx];
                                                            crate::chat::adopt_thread_name(
                                                                ex,
                                                                ft.name,
                                                                ft.presentation.contact_name,
                                                            );
                                                            if crate::chat::should_replace_avatar(
                                                                ex.avatar.as_deref(),
                                                                ft.avatar.as_deref(),
                                                            ) {
                                                                ex.avatar = ft.avatar;
                                                            }
                                                            ex.is_group =
                                                                ex.is_group || ft.is_group;
                                                        } else {
                                                            positions.push(&mut list, ft);
                                                        }
                                                    }
                                                }
                                                if let Ok(groups) =
                                                    crate::chat::get_groups(&s).await
                                                {
                                                    for gt in groups {
                                                        if let Some(idx) = positions.get(&gt.id) {
                                                            let ex = &mut list[idx];
                                                            if !gt.name.is_empty() {
                                                                ex.name = gt.name;
                                                            }
                                                            if crate::chat::should_replace_avatar(
                                                                ex.avatar.as_deref(),
                                                                gt.avatar.as_deref(),
                                                            ) {
                                                                ex.avatar = gt.avatar;
                                                            }
                                                            ex.presentation.posting_restricted = gt.presentation.posting_restricted;
                                                            ex.is_group = true;
                                                        } else {
                                                            positions.push(&mut list, gt);
                                                        }
                                                    }
                                                }
                                                let db_path = crate::store::db_path_for_account(&uin);
                                                crate::store::load_history_into_threads(
                                                    &db_path,
                                                    &mut list,
                                                    crate::store::MessageStore::PRELOAD_MSGS,
                                                );
                                                {
                                                    let mut ps = poll_clone.lock().await;
                                                    *ps = crate::chat::PollState::default();
                                                    let _ = crate::chat::poll_new_messages_scoped(
                                                        &s, &mut ps, &mut list, &login_scope,
                                                    )
                                                    .await;
                                                }
                                                sync_mute_snapshot_for_session(
                                                    &s,
                                                    &mut list,
                                                    &gui_tx_clone,
                                                )
                                                .await;
                                                spawn_archived_chat_sync_for_session(
                                                    &s,
                                                    &gui_tx_clone,
                                                    &ctx_clone,
                                                );
                                                let sync_snapshot = list.clone();
                                                if session_matches_activation(&s, &uin, login_epoch) {
                                                    let _ = gui_tx_clone
                                                        .send(GuiEvent::ThreadsUpdated {
                                                            account: uin.clone(),
                                                            epoch: login_epoch,
                                                            threads: list,
                                                        });
                                                    ctx_clone.request_repaint();

                                                    // Automatically sync Cloud/Group messages upon password login without spamming phone prompt (#73)
                                                    if let Some(wtx) = WORKER_TX.get() {
                                                        let _ = wtx.send(
                                                            WorkerCmd::SyncPhoneMessages {
                                                                threads: sync_snapshot,
                                                                send_phone_prompt: false,
                                                            },
                                                        );
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    Err(e) => {
                                        let _ = gui_tx_clone
                                            .send(GuiEvent::LoginFailed(e.to_string()));
                                        ctx_clone.request_repaint();
                                    }
                                }
                            }));
                        }
                        WorkerCmd::CheckForUpdates { silent } => {
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let res = fetch_github_latest_release(receive_beta_updates()).await;
                                let _ = gui_tx_clone.send(GuiEvent::UpdateCheckFinished {
                                    result: res,
                                    silent,
                                });
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::DownloadAndApplyUpdate {
                            download_url,
                            asset_name,
                            target_version,
                            expected_sha256,
                        } => {
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let _ = gui_tx_clone.send(GuiEvent::UpdateDownloadStatus {
                                    downloading: true,
                                    message: format!(
                                        "Đang tải bản cập nhật v{target_version}…"
                                    ),
                                });
                                ctx_clone.request_repaint();
                                match apply_github_release_update(
                                    &download_url,
                                    &asset_name,
                                    &target_version,
                                    expected_sha256.as_deref(),
                                    &gui_tx_clone,
                                    &ctx_clone,
                                )
                                .await
                                {
                                    Ok(restarting) => {
                                        if restarting {
                                            let _ = gui_tx_clone.send(
                                                GuiEvent::UpdateAppliedAndRestarting(target_version),
                                            );
                                        } else {
                                            let _ = gui_tx_clone.send(
                                                GuiEvent::UpdateDownloadStatus {
                                                    downloading: false,
                                                    message: format!(
                                                        "Đã tải và mở bộ cài đặt {asset_name} (v{target_version})"
                                                    ),
                                                },
                                            );
                                        }
                                    }
                                    Err(e) => {
                                        let _ = gui_tx_clone.send(GuiEvent::UpdateDownloadStatus {
                                            downloading: false,
                                            message: format!("Lỗi cập nhật: {e}"),
                                        });
                                    }
                                }
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::FetchSocialProfile { target_uid } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                let res = s
                                    .get_friend_social_profile(&target_uid)
                                    .await
                                    .map_err(|e| e.to_string());
                                let _ = gui_tx_clone.send(GuiEvent::SocialProfileLoaded(res));
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::FetchGroupMembers { group_id } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                if let Ok((info_map, _)) = crate::chat::fetch_group_profiles(&s, &[group_id.clone()]).await {
                                    if let Some(info) = info_map.get(&group_id) {
                                        let mut member_uids: Vec<String> = Vec::new();
                                        if let Some(arr) = info.get("memVerList").and_then(serde_json::Value::as_array) {
                                            for item in arr {
                                                if let Some(s_val) = item.as_str() {
                                                    let uid = s_val.split('_').next().unwrap_or("").trim();
                                                    if !uid.is_empty() && !member_uids.contains(&uid.to_string()) {
                                                        member_uids.push(uid.to_string());
                                                    }
                                                }
                                            }
                                        }
                                        let creator_id = crate::chat::pick_str(info, &["creatorId"]).unwrap_or_default();
                                        if !creator_id.is_empty() && !member_uids.contains(&creator_id) {
                                            member_uids.insert(0, creator_id.clone());
                                        }
                                        let mut admin_ids: Vec<String> = Vec::new();
                                        if let Some(admins) = info.get("adminIds").and_then(serde_json::Value::as_array) {
                                            for a in admins {
                                                if let Some(aid) = a.as_str() {
                                                    let aid_s = aid.to_string();
                                                    if !member_uids.contains(&aid_s) {
                                                        member_uids.push(aid_s.clone());
                                                    }
                                                    if !admin_ids.contains(&aid_s) {
                                                        admin_ids.push(aid_s);
                                                    }
                                                }
                                            }
                                        }
                                        let mut profiles = serde_json::Map::new();
                                        for chunk in member_uids.chunks(50) {
                                            if let Ok(mp) = crate::chat::get_mini_profiles(&s, chunk).await {
                                                for (k, v) in mp {
                                                    profiles.insert(k, v);
                                                }
                                            }
                                        }
                                        let mut members = Vec::new();
                                        for uid in &member_uids {
                                            let mut m_name = "Thành viên".to_string();
                                            let mut m_ava = None;
                                            if let Some(p) = profiles.get(uid) {
                                                if let Some(n) = crate::chat::pick_str(p, &["displayName", "zaloName", "name"]) {
                                                    if !n.is_empty() {
                                                        m_name = n;
                                                    }
                                                }
                                                if let Some(a) = crate::chat::pick_str(p, &["avatar", "avt"]) {
                                                    if !a.is_empty() && !a.ends_with("/default") {
                                                        m_ava = Some(a);
                                                    }
                                                }
                                            }
                                            let role = if uid == &creator_id {
                                                "creator".to_string()
                                            } else if admin_ids.contains(uid) {
                                                "admin".to_string()
                                            } else {
                                                "member".to_string()
                                            };
                                            members.push(crate::chat::SidebarMember {
                                                id: uid.clone(),
                                                name: m_name,
                                                avatar: m_ava,
                                                role,
                                            });
                                        }
                                        let _ = gui_tx_clone.send(GuiEvent::GroupMembersLoaded {
                                            group_id,
                                            members,
                                        });
                                        ctx_clone.request_repaint();
                                        return;
                                    }
                                }
                                let _ = gui_tx_clone.send(GuiEvent::GroupMembersLoaded {
                                    group_id,
                                    members: Vec::new(),
                                });
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::FetchMySocialAvatars { page, count } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                let res = s
                                    .get_my_social_avatar_list(page, count)
                                    .await
                                    .map_err(|e| e.to_string());
                                let _ = gui_tx_clone.send(GuiEvent::SocialAvatarsLoaded(res));
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::FetchTimelineFeed {
                            friend_uids,
                            shared_media_by_uid,
                        } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                let res = s
                                    .fetch_timeline_feed(&friend_uids, &shared_media_by_uid)
                                    .await
                                    .map_err(|e| e.to_string());
                                let _ = gui_tx_clone.send(GuiEvent::SocialTimelineLoaded(res));
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::ConfirmSyncMsg { sync_id, confirmed } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                match crate::chat::confirm_sync_msg(&s, &sync_id, confirmed).await {
                                    Ok(val) => {
                                        let err_code = val
                                            .get("error_code")
                                            .and_then(serde_json::Value::as_i64)
                                            .unwrap_or(0);
                                        if err_code != 0 {
                                            let err_msg = val
                                                .get("error_message")
                                                .and_then(serde_json::Value::as_str)
                                                .unwrap_or("máy chủ từ chối xác nhận");
                                            crate::logger::log_sync(&format!(
                                                "confirm_sync_msg rejected: sync={sync_id} code={err_code} msg={err_msg}"
                                            ));
                                            if session_matches_active(&s) {
                                                let _ = gui_tx_clone.send(GuiEvent::StatusUpdate(
                                                    format!(
                                                        "⚠️ Xác nhận đồng bộ bị từ chối (mã {err_code}): {err_msg}"
                                                    ),
                                                ));
                                                ctx_clone.request_repaint();
                                            }
                                        } else if session_matches_active(&s) {
                                            let note = if confirmed {
                                                "📲 Đã gửi xác nhận đồng bộ tin nhắn tới máy chủ Zalo…".to_string()
                                            } else {
                                                "Đã từ chối phiên đồng bộ tin nhắn".to_string()
                                            };
                                            let _ = gui_tx_clone.send(GuiEvent::StatusUpdate(note));
                                            ctx_clone.request_repaint();
                                        }
                                    }
                                    Err(err) => {
                                        crate::logger::log_sync(&format!(
                                            "confirm_sync_msg failed: sync={sync_id} err={err}"
                                        ));
                                        if session_matches_active(&s) {
                                            let _ = gui_tx_clone.send(GuiEvent::StatusUpdate(format!(
                                                "⚠️ Không thể gửi xác nhận đồng bộ: {err}"
                                            )));
                                            ctx_clone.request_repaint();
                                        }
                                    }
                                }
                            });
                        }
                        WorkerCmd::ResendPhoneSyncRequest { threads } => {
                            use std::sync::atomic::Ordering;
                            crate::history_sync::PHONE_SYNC_CANCEL.store(true, Ordering::SeqCst);
                            if let Some(active_sid) = crate::history_sync::active_v2_sync_id() {
                                let _ = crate::sync_state::SyncSessionRegistry::global()
                                    .remove_session(&active_sid);
                                crate::history_sync::remove_sync_v2_session(&active_sid);
                                crate::history_sync::set_active_v2_sync_id(None);
                                if crate::history_sync::mark_stale_sync_v2_disposed(&active_sid) {
                                    crate::socket::send_sync_ack_delete(
                                        &active_sid,
                                        crate::socket::SYNC_DISPOSE_OUTDATED,
                                    );
                                }
                            }
                            let wtx_opt = WORKER_TX.get().cloned();
                            let origin_uin = crate::account_manager::active_uin();
                            let origin_epoch = crate::account_manager::account_epoch();
                            tokio::spawn(async move {
                                for _ in 0..20 {
                                    if crate::account_manager::active_uin() != origin_uin
                                        || crate::account_manager::account_epoch() != origin_epoch
                                    {
                                        return;
                                    }
                                    if !crate::history_sync::PHONE_SYNC_RUNNING
                                        .load(Ordering::SeqCst)
                                    {
                                        break;
                                    }
                                    tokio::time::sleep(Duration::from_millis(150)).await;
                                }
                                if crate::account_manager::active_uin() != origin_uin
                                    || crate::account_manager::account_epoch() != origin_epoch
                                {
                                    return;
                                }
                                if let Some(wtx) = wtx_opt {
                                    let _ = wtx.send(WorkerCmd::SyncPhoneMessages {
                                        threads,
                                        send_phone_prompt: true,
                                    });
                                }
                            });
                        }
                        WorkerCmd::SyncPhoneMessages {
                            mut threads,
                            send_phone_prompt,
                        } => {
                            use std::sync::atomic::Ordering;
                            let origin_epoch = crate::account_manager::account_epoch();
                            let run_token = match crate::history_sync::try_begin_phone_sync(
                                origin_epoch,
                                send_phone_prompt,
                            ) {
                                crate::history_sync::BeginPhoneSyncOutcome::Started(token) => token,
                                crate::history_sync::BeginPhoneSyncOutcome::Busy { is_manual } => {
                                    if send_phone_prompt && !is_manual {
                                        crate::history_sync::PHONE_SYNC_CANCEL
                                            .store(true, Ordering::SeqCst);
                                        let origin_uin = crate::account_manager::active_uin();
                                        let _ = gui_tx.send(GuiEvent::PhoneSyncProgress {
                                            uin: origin_uin.clone(),
                                            progress: 0.04,
                                            status: "📲 Đang chuyển sang gửi yêu cầu đồng bộ tới điện thoại…"
                                                .into(),
                                        });
                                        egui_ctx.request_repaint();
                                        let wtx_opt = WORKER_TX.get().cloned();
                                        tokio::spawn(async move {
                                            for _ in 0..30 {
                                                if crate::account_manager::active_uin()
                                                    != origin_uin
                                                    || crate::account_manager::account_epoch()
                                                        != origin_epoch
                                                {
                                                    return;
                                                }
                                                if !crate::history_sync::PHONE_SYNC_RUNNING
                                                    .load(Ordering::SeqCst)
                                                {
                                                    break;
                                                }
                                                tokio::time::sleep(Duration::from_millis(100)).await;
                                            }
                                            if crate::account_manager::active_uin() != origin_uin
                                                || crate::account_manager::account_epoch()
                                                    != origin_epoch
                                            {
                                                return;
                                            }
                                            if let Some(wtx) = wtx_opt {
                                                let _ = wtx.send(WorkerCmd::SyncPhoneMessages {
                                                    threads,
                                                    send_phone_prompt: true,
                                                });
                                            }
                                        });
                                        continue;
                                    }
                                    let _ = gui_tx.send(GuiEvent::StatusUpdate(
                                        "⚠️ Tiến trình đồng bộ tin nhắn đang chạy, vui lòng chờ trong giây lát…".into(),
                                    ));
                                    egui_ctx.request_repaint();
                                    continue;
                                }
                                crate::history_sync::BeginPhoneSyncOutcome::StaleEpoch => {
                                    continue;
                                }
                            };
                            let session_clone = session.clone();
                            let poll_clone = poll_state.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                struct PhoneSyncRunGuard(
                                    Option<crate::history_sync::PhoneSyncRunToken>,
                                );
                                impl Drop for PhoneSyncRunGuard {
                                    fn drop(&mut self) {
                                        if let Some(token) = self.0.take() {
                                            crate::history_sync::finish_phone_sync(token);
                                        }
                                    }
                                }
                                let _run_guard = PhoneSyncRunGuard(Some(run_token));
                                let s = session_clone.lock().await.clone();
                                let sync_uin = s
                                    .login
                                    .as_ref()
                                    .map(|l| l.uin.clone())
                                    .unwrap_or_default();
                                let s_prog = s.clone();
                                let sync_uin_prog = sync_uin.clone();
                                let gui_tx_prog = gui_tx_clone.clone();
                                let ctx_prog = ctx_clone.clone();
                                let res = crate::history_sync::sync_phone_messages_with_report(
                                    &s,
                                    &poll_clone,
                                    &mut threads,
                                    send_phone_prompt,
                                    move |progress, status| {
                                        if session_matches_active(&s_prog)
                                            && crate::account_manager::account_epoch()
                                                == origin_epoch
                                        {
                                            let _ = gui_tx_prog.send(GuiEvent::PhoneSyncProgress {
                                                uin: sync_uin_prog.clone(),
                                                progress,
                                                status,
                                            });
                                            ctx_prog.request_repaint();
                                        }
                                    },
                                )
                                .await;
                                let cancelled = crate::history_sync::PHONE_SYNC_CANCEL
                                    .load(Ordering::Relaxed);
                                let phone_error = crate::history_sync::last_phone_sync_error();
                                if session_matches_active(&s)
                                    && crate::account_manager::account_epoch() == origin_epoch
                                {
                                    match res {
                                        Ok(report) => {
                                            let _ = gui_tx_clone.send(GuiEvent::PhoneSyncFinished {
                                                uin: sync_uin.clone(),
                                                threads,
                                                protocol: report.protocol,
                                                added: report.added,
                                                phone_added: report.phone_added,
                                                cloud_added: report.cloud_added,
                                                active_threads: report.active_threads,
                                                conversations_discovered: report
                                                    .conversations_discovered,
                                                cancelled,
                                                failure_reason: report.failure_reason,
                                                error: report.error,
                                                phone_error,
                                                warnings: report.warnings,
                                            });
                                        }
                                        Err(e) => {
                                            let _ = gui_tx_clone.send(GuiEvent::PhoneSyncFinished {
                                                uin: sync_uin,
                                                threads,
                                                protocol:
                                                    crate::history_sync::PhoneSyncProtocol::CloudOnly,
                                                added: 0,
                                                phone_added: 0,
                                                cloud_added: 0,
                                                active_threads: 0,
                                                conversations_discovered: 0,
                                                cancelled,
                                                failure_reason: None,
                                                error: Some(e.to_string()),
                                                phone_error,
                                                warnings: Vec::new(),
                                            });
                                        }
                                    }
                                    ctx_clone.request_repaint();
                                }
                            });
                        }
                        WorkerCmd::SetProxy { proxy_url } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let res = {
                                    let mut s = session_clone.lock().await;
                                    let r = s
                                        .set_proxy(Some(&proxy_url))
                                        .map_err(|e| e.to_string());
                                    if r.is_ok() {
                                        let _ = s.save_to_file("session.json");
                                    }
                                    r
                                };
                                let _ = gui_tx_clone.send(GuiEvent::ProxyUpdated(res));
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::DownloadFile {
                            url,
                            file_name,
                            download_dir,
                            backup_scope,
                        } => {
                            let admission = downloads().admit(download_dedup_key(
                                &url,
                                &download_dir,
                                Some(&backup_scope),
                            ));
                            let (id, generation, ticket) = match admission {
                                DownloadAdmission::Started {
                                    id,
                                    generation,
                                    ticket,
                                } => (id, generation, ticket),
                                DownloadAdmission::Coalesced {
                                    id,
                                    downloaded,
                                    total,
                                } => {
                                    let _ = gui_tx.send(GuiEvent::DownloadProgress {
                                        id,
                                        name: file_name,
                                        downloaded,
                                        total,
                                        percent: download_percent(downloaded, total),
                                    });
                                    continue;
                                }
                            };
                            let guard = DownloadGuard::new(id, gui_tx.clone());
                            let mut progress =
                                DownloadProgressSink::new(id, file_name.clone(), gui_tx.clone());
                            progress.flush();
                            if let Some(backup_id) =
                                url.strip_prefix("backup-media:").map(str::to_owned)
                            {
                                let tx = gui_tx.clone();
                                let ctx = egui_ctx.clone();
                                tokio::task::spawn_blocking(move || {
                                    let result =
                                        crate::storage_manager::ensure_writable_download_dir(
                                            &download_dir,
                                        )
                                        .and_then(|dir| {
                                            save_backup_media(
                                                &backup_scope,
                                                &backup_id,
                                                &file_name,
                                                &dir,
                                                &generation,
                                                ticket,
                                            )
                                        });
                                    let outcome = download_outcome(&result);
                                    if outcome != DownloadOutcome::Cancelled {
                                        let _ = tx.send(GuiEvent::FileDownloaded(result));
                                    }
                                    guard.settle(outcome);
                                    ctx.request_repaint();
                                });
                                continue;
                            }
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let client = session_clone.lock().await.http.clone();
                                let res = download_attachment_with_original_name(
                                    &client,
                                    &url,
                                    &file_name,
                                    &download_dir,
                                    &generation,
                                    ticket,
                                    &mut progress,
                                )
                                .await;
                                let outcome = download_outcome(&res);
                                if outcome != DownloadOutcome::Cancelled {
                                    let _ = gui_tx_clone.send(GuiEvent::FileDownloaded(res));
                                }
                                guard.settle(outcome);
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::SaveMedia {
                            url,
                            file_name,
                            download_dir,
                            cached_path,
                            backup_scope,
                        } => {
                            let source = match cached_path.as_ref() {
                                Some(path) if url.is_empty() => path.display().to_string(),
                                _ => url.clone(),
                            };
                            let admission = downloads().admit(download_dedup_key(
                                &source,
                                &download_dir,
                                Some(&backup_scope),
                            ));
                            let (id, generation, ticket) = match admission {
                                DownloadAdmission::Started {
                                    id,
                                    generation,
                                    ticket,
                                } => (id, generation, ticket),
                                DownloadAdmission::Coalesced {
                                    id,
                                    downloaded,
                                    total,
                                } => {
                                    let _ = gui_tx.send(GuiEvent::DownloadProgress {
                                        id,
                                        name: file_name,
                                        downloaded,
                                        total,
                                        percent: download_percent(downloaded, total),
                                    });
                                    continue;
                                }
                            };
                            let guard = DownloadGuard::new(id, gui_tx.clone());
                            let mut progress =
                                DownloadProgressSink::new(id, file_name.clone(), gui_tx.clone());
                            progress.flush();
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                if let Some(src_path) = cached_path {
                                    let dl_dir = download_dir.clone();
                                    let fname = file_name.clone();
                                    let media_url = url.clone();
                                    let copy_generation = generation.clone();
                                    let copy_ticket = ticket;
                                    let progress_tx = gui_tx_clone.clone();
                                    let progress_name = file_name.clone();
                                    let cached_copy = tokio::task::spawn_blocking(move || {
                                        if !src_path.is_file() {
                                            return Ok(None);
                                        }
                                        let content_type = src_path
                                            .extension()
                                            .and_then(|e| e.to_str())
                                            .map(|e| match e.to_ascii_lowercase().as_str() {
                                                "mp4" | "m4v" => "video/mp4",
                                                "mov" => "video/quicktime",
                                                "webm" => "video/webm",
                                                "jpg" | "jpeg" => "image/jpeg",
                                                "png" => "image/png",
                                                "webp" => "image/webp",
                                                "gif" => "image/gif",
                                                "bmp" => "image/bmp",
                                                "heic" => "image/heic",
                                                _ => "video/mp4",
                                            })
                                            .unwrap_or("video/mp4");
                                        let url_hint = if media_url.starts_with("http://")
                                            || media_url.starts_with("https://")
                                        {
                                            media_url.as_str()
                                        } else {
                                            ""
                                        };
                                        let clean_name =
                                            crate::storage_manager::sanitize_media_file_name(
                                                &fname,
                                                url_hint,
                                                content_type,
                                                crate::login::unix_now(),
                                            );
                                        let mut throttle =
                                            ProgressThrottle::new(DOWNLOAD_PROGRESS_INTERVAL);
                                        crate::storage_manager::copy_file_to_user_download_dir_cancellable(
                                            &src_path,
                                            &dl_dir,
                                            &clean_name,
                                            &copy_generation,
                                            copy_ticket,
                                            |copied, total| {
                                                if throttle.ready() {
                                                    emit_download_progress(
                                                        id,
                                                        &progress_name,
                                                        copied,
                                                        Some(total),
                                                        &progress_tx,
                                                    );
                                                }
                                            },
                                        )
                                        .map(Some)
                                    })
                                    .await
                                    .map_err(|e| format!("Lỗi tác vụ lưu tập tin: {e}"))
                                    .and_then(|r| r);

                                    match cached_copy {
                                        Ok(Some(saved)) => {
                                            let result = Ok(saved);
                                            let outcome = download_outcome(&result);
                                            if outcome != DownloadOutcome::Cancelled {
                                                let _ = gui_tx_clone.send(GuiEvent::MediaSaved {
                                                    url,
                                                    result,
                                                });
                                            }
                                            guard.settle(outcome);
                                            ctx_clone.request_repaint();
                                            return;
                                        }
                                        Err(e) => {
                                            let outcome =
                                                if e == crate::storage_manager::DOWNLOAD_CANCELLED_MSG
                                                {
                                                    DownloadOutcome::Cancelled
                                                } else {
                                                    DownloadOutcome::Failed(e.clone())
                                                };
                                            if outcome != DownloadOutcome::Cancelled {
                                                let _ = gui_tx_clone.send(GuiEvent::MediaSaved {
                                                    url,
                                                    result: Err(e),
                                                });
                                            }
                                            guard.settle(outcome);
                                            ctx_clone.request_repaint();
                                            return;
                                        }
                                        Ok(None) => {
                                            if !(url.starts_with("http://")
                                                || url.starts_with("https://")
                                                || url.starts_with("backup-media:"))
                                            {
                                                let err = "Không tìm thấy tập tin video trong bộ nhớ đệm"
                                                    .to_string();
                                                let outcome = DownloadOutcome::Failed(err.clone());
                                                if outcome != DownloadOutcome::Cancelled {
                                                    let _ = gui_tx_clone.send(GuiEvent::MediaSaved {
                                                        url,
                                                        result: Err(err),
                                                    });
                                                }
                                                guard.settle(outcome);
                                                ctx_clone.request_repaint();
                                                return;
                                            }
                                        }
                                    }
                                }
                                if let Some(backup_id) =
                                    url.strip_prefix("backup-media:").map(str::to_owned)
                                {
                                    let backup_generation = generation.clone();
                                    let backup_ticket = ticket;
                                    let result = tokio::task::spawn_blocking(move || {
                                        crate::storage_manager::ensure_writable_download_dir(
                                            &download_dir,
                                        )
                                        .and_then(|dir| {
                                            save_backup_media(
                                                &backup_scope,
                                                &backup_id,
                                                &file_name,
                                                &dir,
                                                &backup_generation,
                                                backup_ticket,
                                            )
                                        })
                                    })
                                    .await
                                    .map_err(|e| format!("Lỗi tác vụ lưu tập tin: {e}"))
                                    .and_then(|r| r);
                                    let outcome = download_outcome(&result);
                                    if outcome != DownloadOutcome::Cancelled {
                                        let _ = gui_tx_clone.send(GuiEvent::MediaSaved {
                                            url,
                                            result,
                                        });
                                    }
                                    guard.settle(outcome);
                                    ctx_clone.request_repaint();
                                    return;
                                }
                                let client = session_clone.lock().await.http.clone();
                                let result = save_media_to_downloads(
                                    &client,
                                    &url,
                                    &file_name,
                                    &download_dir,
                                    &generation,
                                    ticket,
                                    &mut progress,
                                )
                                .await;
                                let outcome = download_outcome(&result);
                                if outcome != DownloadOutcome::Cancelled {
                                    let _ = gui_tx_clone.send(GuiEvent::MediaSaved {
                                        url,
                                        result,
                                    });
                                }
                                guard.settle(outcome);
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::CancelDownload { id } => {
                            downloads().cancel(id);
                        }
                        WorkerCmd::LoadPrintPreview {
                            request_id,
                            url,
                            fallback_url,
                            backup_scope,
                        } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let printers = tokio::task::spawn_blocking(
                                    crate::image_print::list_printers,
                                )
                                .await
                                .unwrap_or_default();
                                let client = {
                                    let session_snapshot = session_clone.lock().await.clone();
                                    image_fetch_client(&session_snapshot)
                                };
                                let Some(client) = client else {
                                    let _ = gui_tx_clone.send(GuiEvent::PrintImageFailed {
                                        request_id,
                                        printers,
                                        error: "Không thể tải ảnh: máy khách tải bị lỗi."
                                            .to_string(),
                                    });
                                    ctx_clone.request_repaint();
                                    return;
                                };
                                let load_res = load_printable_image_payload(
                                    &client,
                                    &url,
                                    fallback_url.as_deref(),
                                    &backup_scope,
                                )
                                .await;
                                match load_res {
                                    Ok((image_bytes, image_dims, preview)) => {
                                        let _ = gui_tx_clone.send(GuiEvent::PrintImageReady {
                                            request_id,
                                            printers,
                                            image_bytes,
                                            image_dims,
                                            preview,
                                        });
                                    }
                                    Err(error) => {
                                        let _ = gui_tx_clone.send(GuiEvent::PrintImageFailed {
                                            request_id,
                                            printers,
                                            error,
                                        });
                                    }
                                }
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::LoadPhotoEditorSource {
                            request_id,
                            url,
                            fallback_url,
                            backup_scope,
                        } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let client = {
                                    let session_snapshot = session_clone.lock().await.clone();
                                    image_fetch_client(&session_snapshot)
                                };
                                let Some(client) = client else {
                                    let _ = gui_tx_clone.send(
                                        GuiEvent::PhotoEditorSourceFailed {
                                            request_id,
                                            error: "Không thể tải ảnh: máy khách tải bị lỗi."
                                                .to_string(),
                                        },
                                    );
                                    ctx_clone.request_repaint();
                                    return;
                                };
                                let load_res = load_photo_editor_source(
                                    &client,
                                    &url,
                                    fallback_url.as_deref(),
                                    &backup_scope,
                                )
                                .await;
                                match load_res {
                                    Ok(image) => {
                                        let _ = gui_tx_clone.send(
                                            GuiEvent::PhotoEditorSourceReady {
                                                request_id,
                                                image,
                                            },
                                        );
                                    }
                                    Err(error) => {
                                        let _ = gui_tx_clone.send(
                                            GuiEvent::PhotoEditorSourceFailed {
                                                request_id,
                                                error,
                                            },
                                        );
                                    }
                                }
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::ExecuteImagePrint {
                            request_id,
                            image_bytes,
                            doc_name,
                            options,
                        } => {
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let result = tokio::task::spawn_blocking(move || {
                                    crate::image_print::print_image_bytes(
                                        &image_bytes,
                                        &doc_name,
                                        &options,
                                    )
                                })
                                .await
                                .map_err(|e| format!("Lỗi tác vụ in ảnh: {e}"))
                                .and_then(|r| r);
                                let _ = gui_tx_clone.send(GuiEvent::ImagePrintFinished {
                                    request_id,
                                    result,
                                });
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::ExportPrintPagePng {
                            request_id,
                            image_bytes,
                            doc_name,
                            options,
                            download_dir,
                        } => {
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let result = tokio::task::spawn_blocking(move || {
                                    export_print_page_png_blocking(
                                        &image_bytes,
                                        &doc_name,
                                        &options,
                                        &download_dir,
                                    )
                                })
                                .await
                                .map_err(|e| format!("Lỗi tác vụ xuất trang in PNG: {e}"))
                                .and_then(|r| r);
                                let _ = gui_tx_clone.send(GuiEvent::PrintPageExported {
                                    request_id,
                                    result,
                                });
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::FetchDocPreview {
                            msg_id,
                            url,
                            file_name,
                        } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            let byte_cache = doc_preview_bytes.clone();
                            tokio::spawn(async move {
                                let cached = byte_cache.lock().ok().and_then(|mut cache| {
                                    let (cached_url, bytes) = cache.remove(&msg_id)?;
                                    if cached_url != url {
                                        return None;
                                    }
                                    let bytes_len = msg_id
                                        .len()
                                        .saturating_add(cached_url.len())
                                        .saturating_add(bytes.len());
                                    cache.insert(
                                        msg_id.clone(),
                                        (cached_url, bytes.clone()),
                                        bytes_len,
                                    );
                                    Some(bytes)
                                });
                                let bytes = match cached {
                                    Some(bytes) => bytes,
                                    None => {
                                        let client = {
                                            let session_snapshot =
                                                session_clone.lock().await.clone();
                                            image_fetch_client(&session_snapshot)
                                        };
                                        let Some(client) = client else {
                                            let _ = gui_tx_clone.send(GuiEvent::DocPreviewFailed {
                                                msg_id,
                                                err: "Không thể tải tập tin: máy khách tải bị lỗi."
                                                    .to_string(),
                                            });
                                            ctx_clone.request_repaint();
                                            return;
                                        };
                                        match download_preview_bytes(&client, &url).await {
                                            Ok(raw) => {
                                                let bytes = std::sync::Arc::new(raw);
                                                if let Ok(mut cache) = byte_cache.lock() {
                                                    let bytes_len = msg_id
                                                        .len()
                                                        .saturating_add(url.len())
                                                        .saturating_add(bytes.len());
                                                    cache.insert(
                                                        msg_id.clone(),
                                                        (url.clone(), bytes.clone()),
                                                        bytes_len,
                                                    );
                                                }
                                                bytes
                                            }
                                            Err(err) => {
                                                let _ = gui_tx_clone
                                                    .send(GuiEvent::DocPreviewFailed { msg_id, err });
                                                ctx_clone.request_repaint();
                                                return;
                                            }
                                        }
                                    }
                                };
                                let ext = crate::chat::attachment_file_extension(&file_name);
                                let rendered = tokio::task::spawn_blocking(move || {
                                    let text = crate::doc_preview::extract_text(&bytes, &ext);
                                    let pages = crate::doc_preview::render_visual_pages(
                                        &bytes,
                                        &ext,
                                        crate::doc_preview::MAX_PREVIEW_PAGES,
                                    );
                                    let thumb = pages.first().and_then(|png| decode_doc_thumb(png));
                                    (text, pages, thumb)
                                })
                                .await;
                                let Ok((text, pages, thumb)) = rendered else {
                                    let _ = gui_tx_clone.send(GuiEvent::DocPreviewFailed {
                                        msg_id,
                                        err: "Lỗi tác vụ xem trước tài liệu".to_string(),
                                    });
                                    ctx_clone.request_repaint();
                                    return;
                                };
                                let total = pages.len();
                                let text = match text {
                                    Ok(text) => text,
                                    Err(_) if total > 0 => String::new(),
                                    Err(err) => {
                                        let _ = gui_tx_clone
                                            .send(GuiEvent::DocPreviewFailed { msg_id, err });
                                        ctx_clone.request_repaint();
                                        return;
                                    }
                                };
                                let _ = gui_tx_clone.send(GuiEvent::DocPreviewReady {
                                    msg_id: msg_id.clone(),
                                    text,
                                    thumb,
                                    total_pages: total,
                                    failed_pages: Vec::new(),
                                    pages: Vec::new(),
                                });
                                ctx_clone.request_repaint();
                                for (index, png) in pages.into_iter().enumerate() {
                                    let png = std::sync::Arc::new(png);
                                    let decode_input = png.clone();
                                    let image = tokio::task::spawn_blocking(move || {
                                        decode_doc_page(&decode_input)
                                    })
                                    .await
                                    .ok()
                                    .flatten();
                                    match image {
                                        Some(image) => {
                                            let _ = gui_tx_clone.send(GuiEvent::DocPreviewReady {
                                                msg_id: msg_id.clone(),
                                                text: String::new(),
                                                thumb: None,
                                                total_pages: total,
                                                failed_pages: Vec::new(),
                                                pages: vec![(index, image, png)],
                                            });
                                            ctx_clone.request_repaint();
                                        }
                                        None => {
                                            let failed = u32::try_from(index).unwrap_or(u32::MAX);
                                            let _ = gui_tx_clone.send(GuiEvent::DocPreviewReady {
                                                msg_id: msg_id.clone(),
                                                text: String::new(),
                                                thumb: None,
                                                total_pages: total,
                                                failed_pages: vec![failed],
                                                pages: Vec::new(),
                                            });
                                            ctx_clone.request_repaint();
                                        }
                                    }
                                }
                            });
                        }
                        WorkerCmd::ReadClipboardImage => {
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            tokio::spawn(async move {
                                let result = tokio::task::spawn_blocking(|| {
                                    crate::gui::messages::read_clipboard_image_to_png()
                                        .map(|(path, width, height, _image)| (path, width, height))
                                })
                                .await;
                                let (path, width, height) = match result.ok().flatten() {
                                    Some((path, width, height)) => (Some(path), width, height),
                                    None => (None, 0, 0),
                                };
                                let _ = gui_tx_clone.send(GuiEvent::ClipboardImageReady {
                                    path,
                                    width,
                                    height,
                                });
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::CopyImageToClipboard { request_id, url } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            let decode_sem = media_decode_sem.clone();
                            let fetch_sem = media_fetch_sem.clone();
                            tokio::spawn(async move {
                                let result: Result<(), CopyImageError> =
                                    if url.trim().is_empty()
                                        || url.starts_with("backup-media:")
                                    {
                                        Err(CopyImageError::Unavailable)
                                    } else {
                                        let cache_path = crate::storage_manager::ensure_media_category_dir(
                                            &crate::account_manager::active_uin(),
                                            crate::storage_manager::MediaCategory::Photos,
                                        )
                                        .join(format!("{}.png", hd_cache_key(&url)));
                                        let cached_bytes = std::fs::metadata(&cache_path)
                                            .ok()
                                            .filter(|meta| {
                                                meta.is_file()
                                                    && meta.len()
                                                        <= COPY_IMAGE_MAX_BYTES as u64
                                            })
                                            .and_then(|_| std::fs::read(&cache_path).ok());
                                        let bytes_opt = match cached_bytes {
                                            Some(bytes) => Some(bytes),
                                            None if !url.starts_with("http://")
                                                && !url.starts_with("https://") =>
                                            {
                                                allowed_local_media_path(&url).and_then(
                                                    |path| {
                                                        let meta =
                                                            std::fs::metadata(&path).ok()?;
                                                        if !meta.is_file()
                                                            || meta.len()
                                                                > COPY_IMAGE_MAX_BYTES as u64
                                                        {
                                                            return None;
                                                        }
                                                        std::fs::read(&path).ok()
                                                    },
                                                )
                                            }
                                            None => match fetch_sem.acquire_owned().await {
                                                Ok(_fetch_permit) => {
                                                    let client = {
                                                        let session_snapshot = session_clone
                                                            .lock()
                                                            .await
                                                            .clone();
                                                        image_fetch_client(&session_snapshot)
                                                    };
                                                    match client {
                                                        None => None,
                                                        Some(client) => {
                                                            let fetch_url =
                                                                crate::store::jxl_to_jpg_url(&url);
                                                            let first =
                                                                fetch_image_redirect_validated_bounded(
                                                                    &client,
                                                                    &fetch_url,
                                                                    COPY_IMAGE_MAX_BYTES,
                                                                )
                                                                .await;
                                                            let mut body = first.body;
                                                            if body.is_none()
                                                                && fetch_url != url
                                                                && !first.blocked
                                                            {
                                                                body =
                                                                    fetch_image_redirect_validated_bounded(
                                                                        &client,
                                                                        &url,
                                                                        COPY_IMAGE_MAX_BYTES,
                                                                    )
                                                                    .await
                                                                    .body;
                                                            }
                                                            body
                                                        }
                                                    }
                                                }
                                                Err(_) => None,
                                            },
                                        };
                                        match bytes_opt {
                                            None => Err(CopyImageError::Unavailable),
                                            Some(bytes) => {
                                                match decode_sem.acquire_owned().await {
                                                    Ok(decode_permit) => {
                                                        let hint = url.clone();
                                                        match tokio::task::spawn_blocking(
                                                            move || {
                                                                let _permit_guard =
                                                                    decode_permit;
                                                                if image_header_exceeds_max_dim(
                                                                    &bytes,
                                                                    None,
                                                                    crate::gui::messages::COPY_IMAGE_MAX_SOURCE_DIM,
                                                                ) {
                                                                    return Err(
                                                                        CopyImageError::TooLarge,
                                                                    );
                                                                }
                                                                let Some((
                                                                    dyn_img,
                                                                    _transcoded_png,
                                                                )) =
                                                                    decode_image_with_fallback(
                                                                        &bytes,
                                                                        &hint,
                                                                        crate::gui::messages::COPY_IMAGE_MAX_SOURCE_DIM,
                                                                    )
                                                                else {
                                                                    return Err(
                                                                        CopyImageError::Unavailable,
                                                                    );
                                                                };
                                                                if let Some(error) = crate::gui::messages::copy_image_rejection(
                                                                    dyn_img.width(),
                                                                    dyn_img.height(),
                                                                ) {
                                                                    return Err(error);
                                                                }
                                                                let Some(png) = crate::gui::messages::encode_copy_image_png(
                                                                    &dyn_img,
                                                                ) else {
                                                                    return Err(
                                                                        CopyImageError::Unavailable,
                                                                    );
                                                                };
                                                                if crate::gui::messages::write_clipboard_png(&png) {
                                                                    Ok(())
                                                                } else {
                                                                    Err(CopyImageError::Unavailable)
                                                                }
                                                            },
                                                        )
                                                        .await
                                                        {
                                                            Ok(result) => result,
                                                            Err(_) => {
                                                                Err(CopyImageError::Unavailable)
                                                            }
                                                        }
                                                    }
                                                    Err(_) => Err(CopyImageError::Unavailable),
                                                }
                                            }
                                        }
                                    };
                                let _ = gui_tx_clone.send(GuiEvent::ImageCopiedToClipboard {
                                    request_id,
                                    result,
                                });
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::FetchVideoThumbnail { key, url } => {
                            let session_clone = session.clone();
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            let fetch_sem = media_fetch_sem.clone();
                            let vthumb_sem = video_thumb_sem.clone();
                            let decode_sem = media_decode_sem.clone();
                            tokio::spawn(async move {
                                let media_cache_dir =
                                    crate::account_manager::ensure_media_cache_dir();
                                let cache_path = media_cache_dir.join(format!("{key}.png"));
                                let cached_rgba = if !cache_path.is_file() {
                                    None
                                } else if let Ok(_decode_permit) =
                                    decode_sem.acquire_owned().await
                                {
                                    let hit_path = cache_path.clone();
                                    tokio::task::spawn_blocking(move || {
                                        let _permit_guard = _decode_permit;
                                        match std::fs::read(&hit_path) {
                                            Ok(cached_bytes) => {
                                                match decode_image_bounded(
                                                    &cached_bytes,
                                                    STICKER_IMAGE_DECODE_MAX_DIM,
                                                ) {
                                                    Some(dyn_img) => Some(dyn_img.to_rgba8()),
                                                    None => {
                                                        let _ = std::fs::remove_file(&hit_path);
                                                        None
                                                    }
                                                }
                                            }
                                            Err(_) => None,
                                        }
                                    })
                                    .await
                                    .ok()
                                    .flatten()
                                } else {
                                    let _ = gui_tx_clone.send(GuiEvent::StickerImageFailed {
                                        key: key.clone(),
                                        permanent: false,
                                    });
                                    ctx_clone.request_repaint();
                                    return;
                                };
                                if let Some(rgba) = cached_rgba {
                                    let size = [rgba.width() as usize, rgba.height() as usize];
                                    let color_img = egui::ColorImage::from_rgba_unmultiplied(
                                        size,
                                        rgba.as_raw(),
                                    );
                                    let _ = gui_tx_clone.send(GuiEvent::StickerImageReady {
                                        key,
                                        image: color_img,
                                    });
                                    ctx_clone.request_repaint();
                                    return;
                                }
                                if !video_thumbnail_url_allowed(&url) {
                                    let _ = gui_tx_clone.send(GuiEvent::StickerImageFailed {
                                        key,
                                        permanent: true,
                                    });
                                    ctx_clone.request_repaint();
                                    return;
                                }
                                if !crate::media::is_ffmpeg_available() {
                                    let _ = gui_tx_clone.send(GuiEvent::StickerImageFailed {
                                        key,
                                        permanent: false,
                                    });
                                    ctx_clone.request_repaint();
                                    return;
                                }
                                let Ok(fetch_permit) = fetch_sem.acquire_owned().await else {
                                    let _ = gui_tx_clone.send(GuiEvent::StickerImageFailed {
                                        key,
                                        permanent: false,
                                    });
                                    ctx_clone.request_repaint();
                                    return;
                                };
                                let Some((mut temp_file, temp_path)) =
                                    create_video_thumb_temp(&media_cache_dir)
                                else {
                                    let _ = gui_tx_clone.send(GuiEvent::StickerImageFailed {
                                        key,
                                        permanent: false,
                                    });
                                    ctx_clone.request_repaint();
                                    return;
                                };
                                let client = {
                                    let session_snapshot = session_clone.lock().await.clone();
                                    image_fetch_client(&session_snapshot)
                                };
                                let Some(client) = client else {
                                    drop(temp_file);
                                    let _ = gui_tx_clone.send(GuiEvent::StickerImageFailed {
                                        key,
                                        permanent: false,
                                    });
                                    ctx_clone.request_repaint();
                                    return;
                                };
                                let mut permanent_fail = false;
                                let download_ok = match client
                                    .get(&url)
                                    .timeout(std::time::Duration::from_secs(15))
                                    .header("Referer", "https://chat.zalo.me/")
                                    .send()
                                    .await
                                {
                                    Ok(mut resp) if resp.status().is_success() => {
                                        if resp
                                            .content_length()
                                            .is_some_and(|n| n > MAX_VIDEO_THUMB_DOWNLOAD_BYTES)
                                        {
                                            permanent_fail = true;
                                            false
                                        } else {
                                            let mut written: u64 = 0;
                                            let mut ok = true;
                                            loop {
                                                match resp.chunk().await {
                                                    Ok(Some(chunk)) => {
                                                        written =
                                                            written.saturating_add(chunk.len() as u64);
                                                        if written > MAX_VIDEO_THUMB_DOWNLOAD_BYTES {
                                                            permanent_fail = true;
                                                            ok = false;
                                                            break;
                                                        }
                                                        if temp_file.write_all(&chunk).is_err() {
                                                            ok = false;
                                                            break;
                                                        }
                                                    }
                                                    Ok(None) => break,
                                                    Err(_) => {
                                                        ok = false;
                                                        break;
                                                    }
                                                }
                                            }
                                            ok && written > 0
                                        }
                                    }
                                    Ok(resp) => {
                                        if matches!(resp.status().as_u16(), 403 | 404 | 410) {
                                            permanent_fail = true;
                                        }
                                        false
                                    }
                                    Err(err) => {
                                        if err.is_redirect() {
                                            permanent_fail = true;
                                        }
                                        false
                                    }
                                };
                                drop(fetch_permit);
                                if !download_ok {
                                    drop(temp_file);
                                    let _ = gui_tx_clone.send(GuiEvent::StickerImageFailed {
                                        key,
                                        permanent: permanent_fail,
                                    });
                                    ctx_clone.request_repaint();
                                    return;
                                }
                                if temp_file.commit().is_err() {
                                    let _ = gui_tx_clone.send(GuiEvent::StickerImageFailed {
                                        key,
                                        permanent: false,
                                    });
                                    ctx_clone.request_repaint();
                                    return;
                                }
                                let temp_guard = TempVideoGuard(temp_path);
                                let Ok(_vthumb_permit) = vthumb_sem.acquire_owned().await else {
                                    drop(temp_guard);
                                    let _ = gui_tx_clone.send(GuiEvent::StickerImageFailed {
                                        key,
                                        permanent: false,
                                    });
                                    ctx_clone.request_repaint();
                                    return;
                                };
                                let cache_for_block = cache_path.clone();
                                let path_for_block = temp_guard.0.clone();
                                let res = tokio::task::spawn_blocking(move || {
                                    let _permit = _vthumb_permit;
                                    let png_bytes = extract_first_video_frame_from_file(&path_for_block)?;
                                    let dyn_img = decode_image_bounded(
                                        &png_bytes,
                                        STICKER_IMAGE_DECODE_MAX_DIM,
                                    )?;
                                    let _ = std::fs::write(&cache_for_block, &png_bytes);
                                    Some(dyn_img.to_rgba8())
                                })
                                .await
                                .ok()
                                .flatten();
                                drop(temp_guard);
                                let Some(rgba) = res else {
                                    let _ = gui_tx_clone.send(GuiEvent::StickerImageFailed {
                                        key,
                                        permanent: false,
                                    });
                                    ctx_clone.request_repaint();
                                    return;
                                };
                                let size = [rgba.width() as usize, rgba.height() as usize];
                                let pixels = rgba.as_flat_samples();
                                let color_img = egui::ColorImage::from_rgba_unmultiplied(
                                    size,
                                    pixels.as_slice(),
                                );
                                let _ = gui_tx_clone.send(GuiEvent::StickerImageReady {
                                    key,
                                    image: color_img,
                                });
                                ctx_clone.request_repaint();
                            });
                        }
                        WorkerCmd::LoadThreadMediaPage {
                            thread_id,
                            category,
                            cursor,
                            limit,
                            request_seq,
                        } => {
                            let media_tx = gui_tx.clone();
                            let media_ctx = egui_ctx.clone();
                            tokio::task::spawn_blocking(move || {
                                let page = crate::chat::with_account_storage_lock(|| {
                                    let uin = crate::account_manager::active_uin();
                                    if !crate::account_manager::is_safe_uin(&uin) {
                                        return Err("Thiếu mã tài khoản hiện tại".to_string());
                                    }
                                    let db = crate::store::db_path_for_account(&uin);
                                    let store = crate::store::MessageStore::open(&db)
                                        .map_err(|e| e.to_string())?;
                                    store
                                        .load_thread_media_page(
                                            &thread_id,
                                            category,
                                            cursor.as_deref(),
                                            limit,
                                        )
                                        .map_err(|e| e.to_string())
                                });
                                let _ = media_tx.send(GuiEvent::ThreadMediaPageLoaded {
                                    request_seq,
                                    thread_id,
                                    category,
                                    page,
                                });
                                media_ctx.request_repaint();
                            });
                        }
                        WorkerCmd::SendTyping {
                            thread_id,
                            is_group,
                        } => {
                            let session_clone = session.clone();
                            tokio::spawn(async move {
                                let s = session_clone.lock().await.clone();
                                let _ = crate::chat::send_typing_indicator(&s, &thread_id, is_group).await;
                            });
                        }
                        WorkerCmd::SendSeen {
                            thread_id,
                            is_group,
                            last_msg_id,
                        } => {
                            let session_clone = session.clone();
                            tokio::spawn(async move {
                                if !crate::store::seen_queue_allowed(seen_blocked()) {
                                    return;
                                }
                                let uin = crate::account_manager::active_uin();
                                let Some(db) = outbox_db(&uin) else {
                                    return;
                                };
                                let queued = outbox_store(db, move |store| {
                                    store.queue_seen_mark(&thread_id, is_group, &last_msg_id)
                                })
                                .await;
                                if queued.is_some() {
                                    flush_seen_outbox(session_clone, uin).await;
                                }
                            });
                        }
                    }
                }
            });
        })
    {
        let _ = gui_tx_spawn_err.send(GuiEvent::StatusUpdate(format!(
            "Không thể khởi tạo luồng nền zalo-worker: {err}"
        )));
    }
}

const GITHUB_REPO: &str = "ctdoteam1110/ctdozlite";

pub(crate) async fn fetch_github_latest_release(
    include_beta: bool,
) -> Result<UpdateCheckResult, String> {
    let current_ver = env!("CARGO_PKG_VERSION").to_string();
    let client = reqwest::Client::builder()
        .user_agent(format!("ctdozlite/{current_ver}"))
        .timeout(Duration::from_secs(12))
        .build()
        .map_err(|e| format!("Khởi tạo HTTP client thất bại: {e}"))?;

    let latest_url = format!("https://api.github.com/repos/{GITHUB_REPO}/releases/latest");
    let list_url = format!("https://api.github.com/repos/{GITHUB_REPO}/releases?per_page=10");

    let fetch_from_list = || async {
        if let Ok(resp) = client
            .get(&list_url)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(arr) = resp.json::<serde_json::Value>().await {
                    return arr
                        .as_array()
                        .and_then(|a| crate::updater::select_best_github_release(a, include_beta))
                        .cloned();
                }
            }
        }
        None
    };

    let fetch_latest = || async {
        if let Ok(resp) = client
            .get(&latest_url)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(v) = resp.json::<serde_json::Value>().await {
                    return Some(v);
                }
            }
        }
        None
    };

    let mut rel_json = if include_beta {
        match fetch_from_list().await {
            Some(v) => Some(v),
            None => fetch_latest().await,
        }
    } else {
        match fetch_latest().await {
            Some(v) => Some(v),
            None => fetch_from_list().await,
        }
    };

    // Rate-limit resilient fallback: fetch static `latest.json` directly from GitHub Release CDN
    if rel_json.is_none() {
        let cdn_manifest_url =
            format!("https://github.com/{GITHUB_REPO}/releases/latest/download/latest.json");
        if let Ok(resp) = client.get(&cdn_manifest_url).send().await {
            if resp.status().is_success() {
                if let Ok(manifest) = resp.json::<serde_json::Value>().await {
                    rel_json = Some(manifest);
                }
            }
        }
    }

    let Some(rel) = rel_json else {
        return Err("Không truy cập được máy chủ GitHub Releases API".into());
    };

    let mut meta = crate::updater::parse_github_release_value(
        &rel,
        &current_ver,
        GITHUB_REPO,
        std::env::consts::OS,
        std::env::consts::ARCH,
        include_beta,
    );

    if meta.expected_sha256.is_none() {
        if let (Some(ref s_url), Some(ref b_name)) = (&meta.sha256sums_url, &meta.asset_name) {
            if let Ok(resp) = client.get(s_url).send().await {
                if let Ok(txt) = resp.text().await {
                    meta.expected_sha256 = crate::updater::parse_sha256sums_for_asset(&txt, b_name);
                }
            }
        }
    }

    Ok(UpdateCheckResult {
        current_version: meta.current_version,
        latest_version: meta.latest_version,
        has_update: meta.has_update,
        release_title: meta.release_title,
        release_notes: meta.release_notes,
        html_url: meta.html_url,
        download_url: meta.download_url,
        asset_name: meta.asset_name,
        asset_size: meta.asset_size,
        expected_sha256: meta.expected_sha256,
        published_at: meta.published_at,
    })
}

/// Stream-download the release asset from GitHub Releases with real-time progress reporting,
/// verify binary integrity (PE/ELF magic + SHA-256 checksum when provided) via [`crate::updater`],
/// and atomically replace the running executable in-place with automatic rollback on failure.
async fn apply_github_release_update(
    download_url: &str,
    asset_name: &str,
    target_version: &str,
    expected_sha256: Option<&str>,
    gui_tx: &GuiTx,
    ctx: &egui::Context,
) -> Result<bool, String> {
    let client = reqwest::Client::builder()
        .user_agent(format!("ctdozlite/{target_version}"))
        .timeout(Duration::from_secs(240))
        .build()
        .map_err(|e| format!("Khởi tạo HTTP client thất bại: {e}"))?;

    let req = crate::updater::DownloadRequest {
        url: download_url,
        asset_name,
        expected_sha256,
        expected_size: None,
        limits: crate::updater::DownloadLimits::default(),
    };

    let bytes = crate::updater::download_release(&client, &req, |downloaded, total| {
        let _ = gui_tx.send(GuiEvent::UpdateDownloadProgress { downloaded, total });
        ctx.request_repaint();
    })
    .await?;

    let name_low = asset_name.to_lowercase();
    let is_portable_bin =
        (cfg!(target_os = "windows") && name_low.ends_with(".exe") && !name_low.contains("setup"))
            || (cfg!(target_os = "linux") && name_low.ends_with(".appimage"));

    if is_portable_bin {
        let exe_path = std::env::current_exe().map(|exe| {
            if cfg!(target_os = "linux") {
                crate::updater::portable_install_path(
                    exe,
                    std::env::var_os("APPIMAGE"),
                    std::env::var_os("APPDIR"),
                )
            } else {
                exe
            }
        });
        if let Ok(exe_path) = exe_path {
            #[cfg(target_os = "windows")]
            {
                // On Windows a running .exe cannot be overwritten directly, so rename current exe
                // to `.exe.old` and atomically place the new portable binary at `exe_path`.
                let new_path = exe_path.with_extension("exe.new");
                let old_path = exe_path.with_extension("exe.old");
                if std::fs::write(&new_path, &bytes).is_ok() {
                    let _ = std::fs::remove_file(&old_path);
                    if std::fs::rename(&exe_path, &old_path).is_ok() {
                        if std::fs::rename(&new_path, &exe_path).is_ok() {
                            let args: Vec<String> = std::env::args().skip(1).collect();
                            if std::process::Command::new(&exe_path)
                                .args(&args)
                                .spawn()
                                .is_ok()
                            {
                                return Ok(true);
                            }
                            let _ = std::fs::rename(&old_path, &exe_path);
                        } else {
                            let _ = std::fs::rename(&old_path, &exe_path);
                        }
                    }
                    let _ = std::fs::remove_file(&new_path);
                }
            }
            #[cfg(not(target_os = "windows"))]
            {
                let args: Vec<String> = std::env::args().skip(1).collect();
                if crate::updater::install_release(
                    &bytes,
                    &crate::updater::InstallTarget::Portable(exe_path),
                    |installed_path| {
                        std::process::Command::new(installed_path)
                            .args(&args)
                            .spawn()
                            .map(|_| ())
                            .map_err(|e| e.to_string())
                    },
                )
                .is_ok()
                {
                    return Ok(true);
                }
            }
        }
    }

    // Fallback / Installer mode: save to Downloads (or current directory) via transactional installer
    let dl_dir = std::env::var("USERPROFILE")
        .ok()
        .map(|p| std::path::PathBuf::from(p).join("Downloads"))
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .map(|h| std::path::PathBuf::from(h).join("Downloads"))
        })
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let _ = std::fs::create_dir_all(&dl_dir);
    let dest_path = dl_dir.join(asset_name);

    crate::updater::install_release(
        &bytes,
        &crate::updater::InstallTarget::Installer(dest_path),
        |installer_path| {
            #[cfg(target_os = "windows")]
            {
                std::process::Command::new(installer_path)
                    .spawn()
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            }
            #[cfg(target_os = "macos")]
            {
                std::process::Command::new("open")
                    .arg(installer_path)
                    .spawn()
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            }
            #[cfg(not(any(target_os = "windows", target_os = "macos")))]
            {
                std::process::Command::new("xdg-open")
                    .arg(installer_path)
                    .spawn()
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            }
        },
    )?;
    Ok(false)
}

/// Minimum gap between two progress events sent to the GUI for one download.
const DOWNLOAD_PROGRESS_INTERVAL: Duration = Duration::from_millis(150);

/// Rate limiter for download progress events, so a fast stream does not flood the UI channel
/// (the pattern reviewed in PR #257, adapted to the download-manager events).
struct ProgressThrottle {
    interval: Duration,
    last_report: std::time::Instant,
}

impl ProgressThrottle {
    /// Starts the clock now: the first throttled report is allowed once `interval` has passed.
    fn new(interval: Duration) -> Self {
        Self {
            interval,
            last_report: std::time::Instant::now(),
        }
    }

    /// Returns `true` (and restarts the clock) when a progress event may be sent now.
    fn ready(&mut self) -> bool {
        if self.last_report.elapsed() < self.interval {
            return false;
        }
        self.last_report = std::time::Instant::now();
        true
    }
}

/// One in-flight download transfer, shared by every request coalesced onto it.
struct DownloadTransfer {
    /// Dedup key: media URL (or cached source path) plus the target download directory.
    key: String,
    /// Cancellation ticket shared by the transfer loop and every coalesced row.
    generation: crate::media_resources::RequestGeneration,
    /// GUI row ids attached to the transfer; the first one owns the legacy completion event.
    ids: Vec<u64>,
    /// Latest byte counters, replayed when another row coalesces onto the transfer.
    downloaded: u64,
    total: Option<u64>,
}

/// Result of admitting one download request into [`DOWNLOADS`].
enum DownloadAdmission {
    /// A new transfer was registered; run it with this row id, generation and ticket.
    Started {
        id: u64,
        generation: crate::media_resources::RequestGeneration,
        ticket: u64,
    },
    /// An identical transfer already runs; the new row was attached to it.
    Coalesced {
        id: u64,
        downloaded: u64,
        total: Option<u64>,
    },
}

/// Registry of in-flight downloads: dedup by key, row aliases per transfer, cancel by row id.
struct DownloadRegistry {
    next_id: u64,
    by_key: HashMap<String, u64>,
    by_id: HashMap<u64, u64>,
    transfers: HashMap<u64, DownloadTransfer>,
}

static DOWNLOADS: std::sync::LazyLock<std::sync::Mutex<DownloadRegistry>> =
    std::sync::LazyLock::new(|| {
        std::sync::Mutex::new(DownloadRegistry {
            next_id: 1,
            by_key: HashMap::new(),
            by_id: HashMap::new(),
            transfers: HashMap::new(),
        })
    });

/// The process-wide download registry; a poisoned lock still serves its data.
fn downloads() -> std::sync::MutexGuard<'static, DownloadRegistry> {
    DOWNLOADS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl DownloadRegistry {
    /// Admit a request for `key`: start a transfer, or coalesce the row onto the running one.
    fn admit(&mut self, key: String) -> DownloadAdmission {
        if let Some(owner) = self.by_key.get(&key).copied() {
            if self.transfers.contains_key(&owner) {
                let id = self.next_id;
                self.next_id += 1;
                self.by_id.insert(id, owner);
                if let Some(transfer) = self.transfers.get_mut(&owner) {
                    transfer.ids.push(id);
                    return DownloadAdmission::Coalesced {
                        id,
                        downloaded: transfer.downloaded,
                        total: transfer.total,
                    };
                }
            }
        }
        let id = self.next_id;
        self.next_id += 1;
        let generation = crate::media_resources::RequestGeneration::default();
        let ticket = generation.capture();
        self.by_key.insert(key.clone(), id);
        self.by_id.insert(id, id);
        self.transfers.insert(
            id,
            DownloadTransfer {
                key,
                generation: generation.clone(),
                ids: vec![id],
                downloaded: 0,
                total: None,
            },
        );
        DownloadAdmission::Started {
            id,
            generation,
            ticket,
        }
    }

    /// Row ids currently attached to the transfer owned by `owner`.
    fn ids_for(&self, owner: u64) -> Vec<u64> {
        self.transfers
            .get(&owner)
            .map(|transfer| transfer.ids.clone())
            .unwrap_or_default()
    }

    /// Record the latest counters so a later coalesced row starts from them.
    fn record_progress(&mut self, owner: u64, downloaded: u64, total: Option<u64>) {
        if let Some(transfer) = self.transfers.get_mut(&owner) {
            transfer.downloaded = downloaded;
            transfer.total = total;
        }
    }

    /// Remove the transfer (and every row alias) and return the row ids owed a terminal event.
    fn finish(&mut self, owner: u64) -> Vec<u64> {
        let Some(transfer) = self.transfers.remove(&owner) else {
            return Vec::new();
        };
        if self.by_key.get(&transfer.key) == Some(&owner) {
            self.by_key.remove(&transfer.key);
        }
        for id in &transfer.ids {
            self.by_id.remove(id);
        }
        transfer.ids
    }

    /// Cancel the transfer behind row `id`; every coalesced row of it ends cancelled.
    fn cancel(&mut self, id: u64) {
        if let Some(owner) = self.by_id.get(&id).copied() {
            if let Some(transfer) = self.transfers.get(&owner) {
                transfer.generation.cancel();
            }
        }
    }
}

/// Removes a finished transfer and sends its terminal event to every attached row.
fn finish_download(owner: u64, outcome: DownloadOutcome, gui_tx: &GuiTx) {
    let ids = downloads().finish(owner);
    for id in ids {
        let _ = gui_tx.send(GuiEvent::DownloadFinished {
            id,
            outcome: outcome.clone(),
        });
    }
}

/// Owns one registry transfer so it is removed even when its task is aborted.
struct DownloadGuard {
    owner: u64,
    gui_tx: GuiTx,
    settled: bool,
}

impl DownloadGuard {
    fn new(owner: u64, gui_tx: GuiTx) -> Self {
        Self {
            owner,
            gui_tx,
            settled: false,
        }
    }

    /// Sends the terminal event to every coalesced row and removes the transfer.
    fn settle(mut self, outcome: DownloadOutcome) {
        self.settled = true;
        finish_download(self.owner, outcome, &self.gui_tx);
    }
}

impl Drop for DownloadGuard {
    fn drop(&mut self) {
        if !self.settled {
            finish_download(
                self.owner,
                DownloadOutcome::Failed("Tác vụ tải xuống đã dừng.".to_string()),
                &self.gui_tx,
            );
        }
    }
}

/// Emits throttled [`GuiEvent::DownloadProgress`] for every row coalesced onto one transfer.
struct DownloadProgressSink {
    owner: u64,
    name: String,
    gui_tx: GuiTx,
    throttle: ProgressThrottle,
    downloaded: u64,
    total: Option<u64>,
}

impl DownloadProgressSink {
    fn new(owner: u64, name: String, gui_tx: GuiTx) -> Self {
        Self {
            owner,
            name,
            gui_tx,
            throttle: ProgressThrottle::new(DOWNLOAD_PROGRESS_INTERVAL),
            downloaded: 0,
            total: None,
        }
    }

    /// Records the counters and emits at most one batch of events per interval.
    fn report(&mut self, downloaded: u64, total: Option<u64>) {
        self.downloaded = downloaded;
        self.total = total;
        if self.throttle.ready() {
            self.emit();
        }
    }

    /// Emits the current counters regardless of the throttle (start and end of a transfer).
    fn flush(&mut self) {
        self.emit();
    }

    fn emit(&self) {
        emit_download_progress(
            self.owner,
            &self.name,
            self.downloaded,
            self.total,
            &self.gui_tx,
        );
    }
}

/// Records counters and sends one progress event per row attached to `owner`.
fn emit_download_progress(
    owner: u64,
    name: &str,
    downloaded: u64,
    total: Option<u64>,
    gui_tx: &GuiTx,
) {
    let ids = {
        let mut registry = downloads();
        registry.record_progress(owner, downloaded, total);
        registry.ids_for(owner)
    };
    let percent = download_percent(downloaded, total);
    for id in ids {
        let _ = gui_tx.send(GuiEvent::DownloadProgress {
            id,
            name: name.to_string(),
            downloaded,
            total,
            percent,
        });
    }
}

/// Maps a download result to the panel outcome, treating the cancellation sentinel as cancelled.
fn download_outcome(result: &Result<(String, String), String>) -> DownloadOutcome {
    match result {
        Ok((file_name, path)) => DownloadOutcome::Saved {
            file_name: file_name.clone(),
            path: path.clone(),
        },
        Err(err) if err == crate::storage_manager::DOWNLOAD_CANCELLED_MSG => {
            DownloadOutcome::Cancelled
        }
        Err(err) => DownloadOutcome::Failed(err.clone()),
    }
}

/// Lexically normalized absolute form of a configured download directory string.
fn normalized_download_dir(download_dir: &str) -> String {
    use std::path::Component;
    let raw = std::path::Path::new(download_dir.trim());
    let absolute = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| std::path::PathBuf::from("."))
            .join(raw)
    };
    let mut out = std::path::PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out.to_string_lossy().into_owned()
}

/// Shared identity of one download: its source, the normalized target
/// directory, and for restored backup media the owning account and cache
/// generation so two accounts never coalesce or share a partial file.
fn download_identity(
    source: &str,
    download_dir: &str,
    backup_scope: Option<&BackupMediaScope>,
) -> String {
    let dir = normalized_download_dir(download_dir);
    if source.starts_with("backup-media:") {
        let (account, generation) = backup_scope
            .map(|scope| (scope.account_id.as_str(), scope.generation))
            .unwrap_or(("", 0));
        format!("{source}\u{1f}{dir}\u{1f}backup:{account}:{generation}")
    } else {
        format!("{source}\u{1f}{dir}")
    }
}

/// Dedup key of one download request, derived from [`download_identity`].
fn download_dedup_key(
    source: &str,
    download_dir: &str,
    backup_scope: Option<&BackupMediaScope>,
) -> String {
    download_identity(source, download_dir, backup_scope)
}

/// Completed percentage clamped to 0..=100, present only when the total size is known.
fn download_percent(downloaded: u64, total: Option<u64>) -> Option<u8> {
    let total = total.filter(|total| *total > 0)?;
    Some((downloaded.min(total) as u128 * 100 / total as u128) as u8)
}

/// `.part` sidecar name of one download: the MD5 of its download identity
/// keeps two different sources that sanitize to the same file name from
/// sharing a partial file, and survives process restarts.
fn part_file_name(identity: &str) -> String {
    format!("zalo-download-{}.part", crate::crypto::md5_hex(identity))
}

/// Static Vietnamese message for a failed download request, carrying only the
/// error kind or HTTP status so a signed URL inside the reqwest error text
/// never reaches logs or UI toasts.
fn reqwest_download_error(err: &reqwest::Error) -> String {
    if let Some(status) = err.status() {
        return format!("Máy chủ trả về mã HTTP {status}");
    }
    if err.is_timeout() {
        return "Không thể tải tập tin: hết thời gian chờ".to_string();
    }
    if err.is_connect() {
        return "Không thể kết nối máy chủ tải tập tin".to_string();
    }
    "Không thể tải tập tin".to_string()
}

/// Static Vietnamese message for a failed download body read, carrying only
/// the error kind or HTTP status for the same signed-URL reason.
fn reqwest_stream_error(err: &reqwest::Error) -> String {
    if let Some(status) = err.status() {
        return format!("Máy chủ trả về mã HTTP {status}");
    }
    if err.is_timeout() {
        return "Lỗi đọc dữ liệu tập tin: hết thời gian chờ".to_string();
    }
    "Lỗi đọc dữ liệu tập tin".to_string()
}

/// True when the streamed byte count disagrees with any known expectation:
/// the `Content-Range` end, the `Content-Range` total, or the response
/// `Content-Length` on top of the resumed prefix.
fn download_length_mismatch(
    downloaded: u64,
    resume_from: u64,
    expected_end: Option<u64>,
    expected_total: Option<u64>,
    response_len: Option<u64>,
) -> bool {
    if let Some(end) = expected_end {
        if downloaded != end.saturating_add(1) {
            return true;
        }
    }
    if let Some(total) = expected_total {
        if downloaded != total {
            return true;
        }
    }
    if let Some(len) = response_len {
        if downloaded != resume_from.saturating_add(len) {
            return true;
        }
    }
    false
}

/// Parses `bytes <start>-<end>/<total|*>` from a `Content-Range` header.
fn parse_content_range(value: &str) -> Option<(u64, u64, Option<u64>)> {
    let (unit, rest) = value.trim().split_once(char::is_whitespace)?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (range, total) = rest.trim().split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let start: u64 = start.trim().parse().ok()?;
    let end: u64 = end.trim().parse().ok()?;
    let total = match total.trim() {
        "*" => None,
        total => Some(total.parse().ok()?),
    };
    (start <= end).then_some((start, end, total))
}

/// How the final file name is chosen once the response headers are known.
enum DownloadTargetName {
    /// Already resolved by the caller (attachment original name).
    Fixed(String),
    /// Resolved from the media hint, URL and response `Content-Type`.
    Media { hint: String },
}

impl DownloadTargetName {
    /// Final file name, resolved with the response's content type.
    fn resolve(&self, url: &str, content_type: &str) -> String {
        match self {
            Self::Fixed(name) => name.clone(),
            Self::Media { hint } => crate::storage_manager::sanitize_media_file_name(
                hint,
                url,
                content_type,
                crate::login::unix_now(),
            ),
        }
    }
}

/// Best-effort removal of a partial file, off the runtime thread.
async fn remove_part_file(path: std::path::PathBuf) {
    let _ = tokio::task::spawn_blocking(move || std::fs::remove_file(path)).await;
}

/// Streams `url` into a `.part` sidecar inside `target_dir` and renames it into place when the
/// body ends, resuming a leftover partial with an HTTP `Range` request.
///
/// Resume rules: a partial is resumed with `Range: bytes=<len>-`, and appended to only when the
/// answer is `206` with a `Content-Range` starting at `<len>`. A `200` answer, a missing or
/// mismatched `Content-Range`, a transport error or an HTTP error while resuming restarts once
/// from zero. Transport errors keep the partial for a later resume; cancellation and HTTP
/// refusals delete it. The URL and every protocol parameter stay untouched for the resume.
async fn stream_download_with_resume(
    client: &reqwest::Client,
    url: &str,
    target_dir: std::path::PathBuf,
    name: DownloadTargetName,
    generation: &crate::media_resources::RequestGeneration,
    ticket: u64,
    progress: &mut DownloadProgressSink,
) -> Result<(String, String), String> {
    generation
        .check(ticket)
        .map_err(|_| crate::storage_manager::DOWNLOAD_CANCELLED_MSG.to_string())?;

    let identity = download_identity(url, &target_dir.to_string_lossy(), None);
    let part_path = target_dir.join(part_file_name(&identity));
    let part_path_probe = part_path.clone();
    let existing = tokio::task::spawn_blocking(move || {
        match std::fs::symlink_metadata(&part_path_probe) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let _ = std::fs::remove_file(&part_path_probe);
                0
            }
            Ok(meta) if meta.is_file() => meta.len(),
            _ => 0,
        }
    })
    .await
    .map_err(|e| format!("Lỗi tác vụ kiểm tra tập tin tạm: {e}"))?;

    let mut resume_from = existing;
    let mut restarted = false;
    let total: Option<u64>;
    let expected_end: Option<u64>;
    let expected_response_len: Option<u64>;
    let accepted_resume_from: u64;
    let mut response = loop {
        generation
            .check(ticket)
            .map_err(|_| crate::storage_manager::DOWNLOAD_CANCELLED_MSG.to_string())?;
        let mut request = client.get(url);
        if resume_from > 0 {
            request = request.header(reqwest::header::RANGE, format!("bytes={resume_from}-"));
        }
        match request.send().await {
            Ok(resp) if resp.status().is_success() => {
                if resume_from > 0 && resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
                    restarted = true;
                    resume_from = 0;
                    continue;
                }
                if resume_from > 0 {
                    let content_range = resp
                        .headers()
                        .get(reqwest::header::CONTENT_RANGE)
                        .and_then(|value| value.to_str().ok())
                        .and_then(parse_content_range);
                    match content_range {
                        Some((start, end, full_total))
                            if start == resume_from
                                && full_total.is_none_or(|full| end < full)
                                && resp
                                    .content_length()
                                    .is_none_or(|len| len == end - start + 1) =>
                        {
                            total = full_total;
                            expected_end = Some(end);
                            expected_response_len = resp.content_length();
                            accepted_resume_from = resume_from;
                            break resp;
                        }
                        _ => {
                            restarted = true;
                            resume_from = 0;
                            continue;
                        }
                    }
                } else if resp.status() == reqwest::StatusCode::PARTIAL_CONTENT {
                    remove_part_file(part_path.clone()).await;
                    return Err(
                        "Máy chủ trả về nội dung không đầy đủ cho tập tin".to_string()
                    );
                } else {
                    total = resp.content_length();
                    expected_end = None;
                    expected_response_len = total;
                    accepted_resume_from = 0;
                    break resp;
                }
            }
            Ok(resp) => {
                if resume_from > 0 && !restarted {
                    restarted = true;
                    resume_from = 0;
                    continue;
                }
                remove_part_file(part_path.clone()).await;
                return Err(format!("Máy chủ trả về mã HTTP {}", resp.status()));
            }
            Err(err) => {
                if resume_from > 0 && !restarted {
                    restarted = true;
                    resume_from = 0;
                    continue;
                }
                return Err(reqwest_download_error(&err));
            }
        }
    };

    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let final_name = name.resolve(url, &content_type);

    let (tx, mut rx) = tokio::sync::mpsc::channel::<Option<Vec<u8>>>(4);
    let writer_part = part_path.clone();
    let append = resume_from > 0;
    let writer = tokio::task::spawn_blocking(move || -> Result<(), String> {
        use std::io::Write;
        let append = append
            && !matches!(
                std::fs::symlink_metadata(&writer_part),
                Ok(meta) if meta.file_type().is_symlink()
            );
        if std::fs::symlink_metadata(&writer_part)
            .map(|meta| meta.file_type().is_symlink())
            .unwrap_or(false)
        {
            let _ = std::fs::remove_file(&writer_part);
        }
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true);
        if append {
            options.append(true);
        } else {
            options.truncate(true);
        }
        let file = options
            .open(&writer_part)
            .map_err(|e| format!("Không thể tạo tập tin tạm: {e}"))?;
        let mut writer = std::io::BufWriter::with_capacity(64 * 1024, file);
        while let Some(msg) = rx.blocking_recv() {
            match msg {
                Some(chunk) => writer
                    .write_all(&chunk)
                    .map_err(|e| format!("Không thể ghi tập tin: {e}"))?,
                None => {
                    return writer
                        .flush()
                        .map_err(|e| format!("Không thể ghi tập tin: {e}"));
                }
            }
        }
        writer
            .flush()
            .map_err(|e| format!("Không thể ghi tập tin: {e}"))
    });

    let mut downloaded = resume_from;
    progress.report(downloaded, total);
    let mut cancelled = false;
    let mut stream_err: Option<String> = None;
    loop {
        if generation.check(ticket).is_err() {
            cancelled = true;
            break;
        }
        match response.chunk().await {
            Ok(Some(chunk)) => {
                downloaded += chunk.len() as u64;
                progress.report(downloaded, total);
                if tx.send(Some(chunk.to_vec())).await.is_err() {
                    break;
                }
            }
            Ok(None) => {
                let _ = tx.send(None).await;
                break;
            }
            Err(err) => {
                stream_err = Some(reqwest_stream_error(&err));
                break;
            }
        }
    }
    drop(tx);
    let writer_res = writer
        .await
        .map_err(|e| format!("Lỗi tác vụ lưu tập tin: {e}"))
        .and_then(|result| result);

    if cancelled {
        remove_part_file(part_path).await;
        return Err(crate::storage_manager::DOWNLOAD_CANCELLED_MSG.to_string());
    }
    if let Some(err) = stream_err {
        return Err(err);
    }
    if let Err(err) = writer_res {
        remove_part_file(part_path).await;
        return Err(err);
    }
    if generation.check(ticket).is_err() {
        remove_part_file(part_path).await;
        return Err(crate::storage_manager::DOWNLOAD_CANCELLED_MSG.to_string());
    }
    if download_length_mismatch(
        downloaded,
        accepted_resume_from,
        expected_end,
        total,
        expected_response_len,
    ) {
        return Err(
            "Tải xuống chưa hoàn tất: kích thước tập tin không khớp".to_string(),
        );
    }
    progress.flush();

    let finalize_dir = target_dir;
    let part_for_finalize = part_path;
    tokio::task::spawn_blocking(move || {
        crate::storage_manager::finalize_part_file(&finalize_dir, &final_name, &part_for_finalize)
    })
    .await
    .map_err(|e| format!("Lỗi tác vụ hoàn tất tập tin: {e}"))?
}

/// Download a Zalo file attachment (`share.file` / `chat.file` / `/renewMedia`) and save it
/// directly inside the resolved user download directory using the sender's original filename
/// instead of `renewMedia.doc` (#74), streaming through the resumable `.part` path.
async fn download_attachment_with_original_name(
    client: &reqwest::Client,
    url: &str,
    file_name: &str,
    download_dir: &str,
    generation: &crate::media_resources::RequestGeneration,
    ticket: u64,
    progress: &mut DownloadProgressSink,
) -> Result<(String, String), String> {
    let dl_dir = download_dir.to_owned();
    let target_dir = tokio::task::spawn_blocking(move || {
        crate::storage_manager::ensure_writable_download_dir(&dl_dir)
    })
    .await
    .map_err(|e| format!("Lỗi tác vụ kiểm tra thư mục tải về: {e}"))??;

    let clean_name = crate::chat::resolve_attachment_file_name(Some(file_name), file_name, url);
    stream_download_with_resume(
        client,
        url,
        target_dir,
        DownloadTargetName::Fixed(clean_name),
        generation,
        ticket,
        progress,
    )
    .await
}

/// Download a photo or video and save it directly into the resolved user download directory,
/// streaming through the resumable `.part` path so large videos do not spike RAM.
async fn save_media_to_downloads(
    client: &reqwest::Client,
    url: &str,
    hint: &str,
    download_dir: &str,
    generation: &crate::media_resources::RequestGeneration,
    ticket: u64,
    progress: &mut DownloadProgressSink,
) -> Result<(String, String), String> {
    let dl_dir = download_dir.to_owned();
    let target_dir = tokio::task::spawn_blocking(move || {
        crate::storage_manager::ensure_writable_download_dir(&dl_dir)
    })
    .await
    .map_err(|e| format!("Lỗi tác vụ kiểm tra thư mục tải về: {e}"))??;

    stream_download_with_resume(
        client,
        url,
        target_dir,
        DownloadTargetName::Media {
            hint: hint.to_string(),
        },
        generation,
        ticket,
        progress,
    )
    .await
}

/// Download attachment bytes for in-app preview, bounded at 10 MiB (no disk write).
async fn fetch_and_parse_zinstant_card(
    url: &str,
    base: &crate::chat::OaRichCard,
) -> Option<crate::chat::OaRichCard> {
    const MAX_ZINSTANT_HTML_BYTES: usize = 512 * 1024;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .ok()?;
    let mut resp = client
        .get(url)
        .header("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64)")
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    if resp
        .content_length()
        .is_some_and(|len| len > MAX_ZINSTANT_HTML_BYTES as u64)
    {
        return None;
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await.ok()? {
        if buf.len().saturating_add(chunk.len()) > MAX_ZINSTANT_HTML_BYTES {
            return None;
        }
        buf.extend_from_slice(&chunk);
    }
    let html = String::from_utf8_lossy(&buf);
    crate::chat::parse_zinstant_html(&html, base)
}

/// Worker-side LRU of downloaded document-preview bytes keyed by message id.
///
/// Each entry keeps its source URL so a stale URL (or another account reusing
/// the id) is never served from cache. At most [`DOC_PREVIEW_CACHE_ENTRIES`]
/// entries live under a hard byte budget and whole entries are evicted, so
/// reopening a document reuses its bytes without re-downloading while memory
/// stays bounded.
type DocPreviewByteCache = std::sync::Mutex<
    crate::mem_compact::BoundedCache<String, (String, std::sync::Arc<Vec<u8>>)>,
>;

/// Entries kept in the worker document-preview byte cache.
const DOC_PREVIEW_CACHE_ENTRIES: usize = 2;
/// Byte budget of the worker document-preview cache: two max-size documents plus keys.
const DOC_PREVIEW_CACHE_MAX_BYTES: usize = 2 * crate::doc_preview::MAX_PREVIEW_BYTES + 64 * 1024;

/// Downscaled RGBA thumbnail for the document bubble card.
fn decode_doc_thumb(png: &[u8]) -> Option<egui::ColorImage> {
    let dyn_img = image::load_from_memory(png).ok()?;
    let small = if dyn_img.width() > 360 || dyn_img.height() > 480 {
        dyn_img.thumbnail(360, 480)
    } else {
        dyn_img
    };
    let rgba = small.to_rgba8();
    let size = [rgba.width() as usize, rgba.height() as usize];
    Some(egui::ColorImage::from_rgba_unmultiplied(
        size,
        rgba.as_flat_samples().as_slice(),
    ))
}

/// Decode one rendered page PNG into RGBA pixels.
///
/// Runs on a blocking thread: the egui update path only uploads the result as
/// a texture and never decodes a PNG itself.
fn decode_doc_page(png: &[u8]) -> Option<egui::ColorImage> {
    let dyn_img = image::load_from_memory(png).ok()?;
    let rgba = dyn_img.to_rgba8();
    let size = [rgba.width() as usize, rgba.height() as usize];
    Some(egui::ColorImage::from_rgba_unmultiplied(
        size,
        rgba.as_flat_samples().as_slice(),
    ))
}

async fn download_preview_bytes(
    client: &reqwest::Client,
    url: &str,
) -> Result<Vec<u8>, String> {
    if !crate::chat::is_safe_external_image_url(url) {
        return Err("Liên kết tập tin không an toàn.".to_string());
    }
    let mut resp = match crate::chat::fetch_sender_url_manual_redirects(
        client,
        url,
        std::time::Duration::from_secs(35),
        &[],
    )
    .await
    {
        Ok(resp) => resp,
        Err(crate::chat::SenderFetchError::Blocked) => {
            return Err("Liên kết tập tin không an toàn.".to_string());
        }
        Err(crate::chat::SenderFetchError::TimedOut) => {
            return Err("Không thể tải tập tin: hết thời gian chờ".to_string());
        }
        Err(crate::chat::SenderFetchError::Transport(e)) => {
            return Err(format!("Không thể tải tập tin: {e}"));
        }
    };
    if !resp.status().is_success() {
        return Err(format!("Máy chủ trả về mã HTTP {}", resp.status()));
    }
    if resp
        .content_length()
        .is_some_and(|len| len > crate::doc_preview::MAX_PREVIEW_BYTES as u64)
    {
        return Err("File quá lớn để xem trước (>10MB), hãy tải về.".to_string());
    }
    let cap = resp
        .content_length()
        .map(|len| len.min(crate::doc_preview::MAX_PREVIEW_BYTES as u64) as usize)
        .unwrap_or(0);
    let mut buf = Vec::with_capacity(cap);
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("Lỗi đọc dữ liệu tập tin: {e}"))?
    {
        if buf.len().saturating_add(chunk.len()) > crate::doc_preview::MAX_PREVIEW_BYTES {
            return Err("File quá lớn để xem trước (>10MB), hãy tải về.".to_string());
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// Sidecar recording the source URL that produced a cached image file, so a rotating
/// `?time=`/expiry token under an unchanged texture key can invalidate the pixels.
fn cache_provenance_path(cache_path: &std::path::Path) -> std::path::PathBuf {
    cache_path.with_extension("url")
}

/// Whether a cached avatar must be refetched because the incoming URL is fresher.
///
/// Directional and signature-based: only a newer `?time=` token for the same avatar file
/// invalidates the cached pixels, so an older snapshot from another surface can never
/// replace newer ones and CDN spellings (`s120` vs `s160`, query order) compare equal.
/// A pre-existing cache without a provenance sidecar counts as stale when the incoming URL
/// carries a time token: the pixels predate token tracking and are refetched once instead
/// of being relabelled as fresh.
fn cached_avatar_source_is_stale(recorded: Option<&str>, incoming: &str) -> bool {
    if !incoming.starts_with("http") {
        return false;
    }
    match recorded.map(str::trim).filter(|r| !r.is_empty()) {
        Some(recorded) => crate::chat::avatar_url_is_fresher(Some(recorded), Some(incoming)),
        None => crate::chat::avatar_url_time(Some(incoming)) > 0,
    }
}

/// Whether an in-flight avatar fetch must drop its result: the provenance sidecar already
/// records a different source URL that is not older than this task's, so installing these
/// pixels would regress a concurrent, fresher fetch under the same texture key.
fn provenance_blocks_install(current: Option<&str>, incoming: &str) -> bool {
    if !incoming.starts_with("http") {
        return false;
    }
    let Some(current) = current.map(str::trim).filter(|u| !u.is_empty()) else {
        return false;
    };
    current != incoming && !crate::chat::avatar_url_is_fresher(Some(current), Some(incoming))
}

/// Maximum pixel dimension for decoded GUI textures by key prefix.
pub(crate) fn target_decode_max_dim(key: &str) -> u32 {
    if key.starts_with("avt_") || key.starts_with("ava_") {
        128
    } else if key.starts_with("hd_") {
        2048
    } else {
        720
    }
}

/// Decode dimension bound for one `FetchStickerImage` payload, enforced
/// before any pixels are allocated.
///
/// The bound is the largest display cap in [`target_decode_max_dim`] (`hd_`
/// at 2048): stickers, previews and avatars are only ever thumbnailed or
/// cropped down from a source of at most this size, and avatar sources
/// legitimately exceed their 128 px display size before the circular crop.
const STICKER_IMAGE_DECODE_MAX_DIM: u32 = 2048;

/// Decode dimension bound for one animation frame (GIF canvas or WebP frame).
///
/// Frames are displayed at [`ANIM_FRAME_MAX_DIM`] (320 px), but animated
/// sticker canvases arrive larger and are downscaled after decoding, so the
/// decode bound allows those sources while keeping one frame's allocation
/// near 32 MiB.
const ANIM_DECODE_MAX_DIM: u32 = 2048;

/// Ceiling for the per-decode allocation bound, matching the `image` crate's
/// default `max_alloc` so no decode bound here exceeds the crate default.
const DECODE_MAX_ALLOC_CAP: u64 = 512 * 1024 * 1024;

/// Strict `image::Limits` pairing a dimension cap with an allocation cap.
///
/// The allocation cap is eight bytes per pixel at `max_dim` squared, which
/// covers every `DynamicImage` storage variant at the dimension cap, and it
/// never exceeds [`DECODE_MAX_ALLOC_CAP`].
fn decode_limits_for_max_dim(max_dim: u32) -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(max_dim);
    limits.max_image_height = Some(max_dim);
    limits.max_alloc =
        Some((u64::from(max_dim) * u64::from(max_dim) * 8).min(DECODE_MAX_ALLOC_CAP));
    limits
}

/// Header dimensions of `bytes`, read without decoding any pixels.
///
/// The format is guessed from the signature when `format` is `None` and taken
/// from `format` otherwise. `None` means the header could not be read
/// (unknown signature or truncated header); callers then fall back to their
/// existing decode attempts, which stay limit-bounded.
fn image_header_dimensions(
    bytes: &[u8],
    format: Option<image::ImageFormat>,
) -> Option<(u32, u32)> {
    let reader = match format {
        Some(format) => image::ImageReader::with_format(std::io::Cursor::new(bytes), format),
        None => image::ImageReader::new(std::io::Cursor::new(bytes))
            .with_guessed_format()
            .ok()?,
    };
    reader.into_dimensions().ok()
}

/// True when the readable header of `bytes` claims a dimension above `max_dim`.
fn image_header_exceeds_max_dim(
    bytes: &[u8],
    format: Option<image::ImageFormat>,
    max_dim: u32,
) -> bool {
    image_header_dimensions(bytes, format)
        .is_some_and(|(width, height)| width > max_dim || height > max_dim)
}

/// Decode `bytes` with guessed format under strict dimension and allocation
/// limits, rejecting an oversized header before any pixel allocation.
fn decode_image_bounded(bytes: &[u8], max_dim: u32) -> Option<image::DynamicImage> {
    if image_header_exceeds_max_dim(bytes, None, max_dim) {
        return None;
    }
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    reader.limits(decode_limits_for_max_dim(max_dim));
    reader.decode().ok()
}

/// Decode `bytes` as `format` under strict dimension and allocation limits,
/// rejecting an oversized header before any pixel allocation.
fn decode_image_bounded_with_format(
    bytes: &[u8],
    format: image::ImageFormat,
    max_dim: u32,
) -> Option<image::DynamicImage> {
    if image_header_exceeds_max_dim(bytes, Some(format), max_dim) {
        return None;
    }
    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), format);
    reader.limits(decode_limits_for_max_dim(max_dim));
    reader.decode().ok()
}

/// Decode an image in memory with guessed format (PNG/JPEG/GIF/WebP/BMP/ICO/TIFF/QOI/PNM),
/// then extension-hinted format (e.g. TGA), falling back to `ffmpeg` pipe
/// transcoding (e.g. AVIF/HEIC/JXL) when available.
///
/// Every path is bounded by `max_dim`: a readable header claiming a larger
/// dimension is rejected before decoding, and no payload is handed to
/// `ffmpeg` for a full-size transcode once its header is known oversized.
fn decode_image_with_fallback(
    bytes: &[u8],
    hint_url_or_path: &str,
    max_dim: u32,
) -> Option<(image::DynamicImage, Option<Vec<u8>>)> {
    if let Some(img) = decode_image_bounded(bytes, max_dim) {
        return Some((img, None));
    }
    let clean_hint = hint_url_or_path
        .split(['?', '#'])
        .next()
        .unwrap_or(hint_url_or_path);
    if let Some(ext) = std::path::Path::new(clean_hint)
        .extension()
        .and_then(|e| e.to_str())
    {
        if let Some(fmt) = image::ImageFormat::from_extension(ext) {
            if image_header_exceeds_max_dim(bytes, Some(fmt), max_dim) {
                return None;
            }
            if let Some(img) = decode_image_bounded_with_format(bytes, fmt, max_dim) {
                return Some((img, None));
            }
        }
    }
    if image_header_exceeds_max_dim(bytes, None, max_dim) {
        return None;
    }
    if !crate::media::is_ffmpeg_available() {
        return None;
    }
    let png_bytes = transcode_pipe_to_png_with_ffmpeg(bytes, None)?;
    let img = decode_image_bounded(&png_bytes, max_dim)?;
    Some((img, Some(png_bytes)))
}

/// Whether a video-thumbnail download may start for `url`: sender-controlled
/// video URLs must pass the shared external-image gate before any fetch.
fn video_thumbnail_url_allowed(url: &str) -> bool {
    crate::chat::is_safe_external_image_url(url)
}

/// 128 bits of OS CSPRNG entropy rendered as lowercase hex.
fn video_thumb_random_hex() -> Option<String> {
    let mut entropy = [0u8; 16];
    getrandom::fill(&mut entropy).ok()?;
    let mut hex = String::with_capacity(32);
    for byte in entropy {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Some(hex)
}

/// Private temp path for one downloaded video inside the app cache directory:
/// an unpredictable CSPRNG component replaces the former predictable
/// pid-plus-counter name in the shared system temp directory.
fn video_thumb_temp_path(cache_dir: &std::path::Path, random_hex: &str) -> std::path::PathBuf {
    cache_dir.join(format!("ctdozlite_vthumb_{random_hex}.bin"))
}

/// Create an exclusive private temp file for one downloaded video.
///
/// Retries with a fresh CSPRNG component when creation collides, mirroring
/// the forwarded-photo temp writer; the partial file is mode `0600` on Unix
/// and is removed on every uncommitted drop.
fn create_video_thumb_temp(
    cache_dir: &std::path::Path,
) -> Option<(crate::media_resources::AtomicPrivateFile, std::path::PathBuf)> {
    for _ in 0..8 {
        let random_hex = video_thumb_random_hex()?;
        let destination = video_thumb_temp_path(cache_dir, &random_hex);
        if let Ok(file) =
            crate::media_resources::AtomicPrivateFile::create(&destination, &random_hex)
        {
            return Some((file, destination));
        }
    }
    None
}

/// Removes the committed video-thumbnail temp file on drop.
struct TempVideoGuard(std::path::PathBuf);

impl Drop for TempVideoGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

const FFMPEG_TRANSCODE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const MAX_TRANSCODE_PNG_BYTES: usize = 32 * 1024 * 1024;
const MAX_VIDEO_THUMB_DOWNLOAD_BYTES: u64 = 32 * 1024 * 1024;

/// Byte cap for a copy-to-clipboard photo fetch or local read: the same
/// bound as a full-resolution (`hd_`) photo fetch, since copying needs the
/// full-size image that the transcode path already accepts at this size.
const COPY_IMAGE_MAX_BYTES: usize = MAX_TRANSCODE_PNG_BYTES;

/// Byte cap for one `FetchStickerImage` network or `local://` read: preview-sized
/// fetches (thumbs, stickers, avatars) use the shared preview limit, while
/// full-resolution (`hd_`) fetches use the worker's transcode bound.
fn image_fetch_byte_cap(key: &str) -> usize {
    if key.starts_with("hd_") {
        MAX_TRANSCODE_PNG_BYTES
    } else {
        crate::media_resources::PREVIEW_LIMIT
    }
}

/// Lexically resolve `.` and `..` components without touching the filesystem.
fn normalize_lexical_path(path: &std::path::Path) -> std::path::PathBuf {
    let mut out = std::path::PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::RootDir => out.push(std::path::MAIN_SEPARATOR.to_string()),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::Normal(part) => out.push(part),
            std::path::Component::Prefix(prefix) => out.push(prefix.as_os_str()),
        }
    }
    out
}

/// True when `candidate` names a file strictly inside one of `roots`, after
/// lexical `..` resolution, so traversal and sibling-prefix escapes fail.
fn local_media_path_within(candidate: &std::path::Path, roots: &[std::path::PathBuf]) -> bool {
    let normalized = normalize_lexical_path(candidate);
    roots.iter().any(|root| {
        let root = normalize_lexical_path(root);
        !root.as_os_str().is_empty() && normalized.starts_with(&root) && normalized != root
    })
}

/// Resolve a `local://` fetch URL to a readable path only when it stays inside
/// the app's own cache or media trees; arbitrary absolute paths are denied.
fn allowed_local_media_path(url: &str) -> Option<std::path::PathBuf> {
    let raw = url.strip_prefix("local://")?;
    let candidate = std::path::Path::new(raw);
    let roots = [
        crate::storage_manager::cache_root(),
        crate::storage_manager::media_root(),
    ];
    if !local_media_path_within(candidate, &roots) {
        return None;
    }
    if let Ok(canonical) = candidate.canonicalize() {
        let inside = roots.iter().any(|root| {
            root.canonicalize()
                .map(|resolved| canonical.starts_with(&resolved))
                .unwrap_or(false)
        });
        if !inside {
            return None;
        }
    }
    Some(candidate.to_path_buf())
}

/// Outcome of a redirect-validated bounded image fetch.
#[derive(Default)]
struct ImageFetchResult {
    body: Option<Vec<u8>>,
    status: Option<reqwest::StatusCode>,
    blocked: bool,
    timed_out: bool,
}

/// Shared manual-redirect image-fetch client for a session jar/proxy pair,
/// rebuilt only when the jar identity or proxy setting changes. Fails closed:
/// when the client cannot be built this returns `None` (and caches
/// nothing), so callers skip the fetch instead of silently falling back to
/// the session client whose redirects are not site-validated. The client
/// never follows redirects itself (`Policy::none`); every consumer must
/// fetch through [`crate::chat::fetch_sender_url_manual_redirects`], whose
/// loop re-validates each hop lexically and by DNS before connecting.
fn image_fetch_client(session: &crate::session::Session) -> Option<reqwest::Client> {
    static IMAGE_CLIENT_CACHE: std::sync::OnceLock<
        std::sync::Mutex<Option<(usize, Option<String>, reqwest::Client)>>,
    > = std::sync::OnceLock::new();
    let cache = IMAGE_CLIENT_CACHE.get_or_init(|| std::sync::Mutex::new(None));
    let jar_id = std::sync::Arc::as_ptr(&session.jar) as usize;
    let mut slot = cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((id, proxy, client)) = slot.as_ref() {
        if *id == jar_id && *proxy == session.proxy_url {
            return Some(client.clone());
        }
    }
    let built = crate::session::build_manual_redirect_image_client(
        &session.jar,
        session.proxy_url.as_deref(),
    )
    .ok()?;
    *slot = Some((jar_id, session.proxy_url.clone(), built.clone()));
    Some(built)
}

/// Fetch one image through the manual-redirect client (see
/// [`image_fetch_client`]), validating the initial URL and every redirect
/// hop lexically and by DNS inside
/// [`crate::chat::fetch_sender_url_manual_redirects`], and reading at most
/// `cap` bytes.
async fn fetch_image_redirect_validated_bounded(
    client: &reqwest::Client,
    raw_url: &str,
    cap: usize,
) -> ImageFetchResult {
    let headers = [
        (
            reqwest::header::HeaderName::from_static("accept"),
            reqwest::header::HeaderValue::from_static(
                "image/avif,image/webp,image/apng,image/*,*/*;q=0.8",
            ),
        ),
        (
            reqwest::header::HeaderName::from_static("referer"),
            reqwest::header::HeaderValue::from_static("https://chat.zalo.me/"),
        ),
    ];
    let response = match crate::chat::fetch_sender_url_manual_redirects(
        client,
        raw_url,
        std::time::Duration::from_secs(12),
        &headers,
    )
    .await
    {
        Ok(resp) => resp,
        Err(crate::chat::SenderFetchError::Blocked) => {
            return ImageFetchResult { blocked: true, ..Default::default() };
        }
        Err(crate::chat::SenderFetchError::TimedOut) => {
            return ImageFetchResult { timed_out: true, ..Default::default() };
        }
        Err(crate::chat::SenderFetchError::Transport(_)) => {
            return ImageFetchResult::default();
        }
    };
    let status = response.status();
    if status.is_success() {
        let body = crate::media_resources::read_bounded_response(response, cap).await.ok();
        return ImageFetchResult { body, status: Some(status), ..Default::default() };
    }
    ImageFetchResult { status: Some(status), ..Default::default() }
}

/// Transcode stdin media bytes to PNG via `ffmpeg` without flashing a console window on Windows.
fn transcode_pipe_to_png_with_ffmpeg(bytes: &[u8], vf: Option<&str>) -> Option<Vec<u8>> {
    let mut cmd = crate::media::ffmpeg_command();
    cmd.args(["-hide_banner", "-loglevel", "error", "-i", "pipe:0", "-vframes", "1"]);
    if let Some(filter) = vf {
        cmd.args(["-vf", filter]);
    }
    cmd.args(["-f", "image2pipe", "-vcodec", "png", "pipe:1"]);
    crate::media::run_bounded_pipe_command(
        &mut cmd,
        Some(bytes),
        FFMPEG_TRANSCODE_TIMEOUT,
        MAX_TRANSCODE_PNG_BYTES,
    )
}

/// Extract the first video frame via the system `ffmpeg` into a downscaled PNG thumbnail.
/// Called on a blocking thread; returns `None` on any failure (no ffmpeg, bad bytes,
/// decode error) so the caller can keep the fallback card.
fn extract_first_video_frame_from_file(path: &std::path::Path) -> Option<Vec<u8>> {
    let mut cmd = crate::media::ffmpeg_command();
    cmd.args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(path)
        .args([
            "-vframes",
            "1",
            "-vf",
            "scale=480:-1",
            "-f",
            "image2pipe",
            "-vcodec",
            "png",
            "pipe:1",
        ]);
    crate::media::run_bounded_pipe_command(
        &mut cmd,
        None,
        FFMPEG_TRANSCODE_TIMEOUT,
        MAX_TRANSCODE_PNG_BYTES,
    )
}

/// Frames kept per animated image: bounded texture memory while motion is still visible.
const ANIM_MAX_FRAMES: usize = 8;
/// Longest edge of one animation frame; bubbles draw thumbnails rather than full photos.
const ANIM_FRAME_MAX_DIM: u32 = 320;
/// Delay used when a container carries no usable per-frame duration.
const ANIM_DEFAULT_DELAY_MS: u32 = 100;

/// Clamp one frame delay into a range that neither freezes nor spins the repaint loop.
fn anim_delay(ms: u32) -> u32 {
    if ms == 0 {
        ANIM_DEFAULT_DELAY_MS
    } else {
        ms.clamp(20, 1000)
    }
}

/// Downscale one decoded frame to [`ANIM_FRAME_MAX_DIM`] and convert it for `egui`.
fn anim_frame_color_image(frame: &image::RgbaImage) -> egui::ColorImage {
    let scaled;
    let rgba = if frame.width() > ANIM_FRAME_MAX_DIM || frame.height() > ANIM_FRAME_MAX_DIM {
        scaled = image::imageops::thumbnail(frame, ANIM_FRAME_MAX_DIM, ANIM_FRAME_MAX_DIM);
        &scaled
    } else {
        frame
    };
    egui::ColorImage::from_rgba_unmultiplied(
        [rgba.width() as usize, rgba.height() as usize],
        rgba.as_raw(),
    )
}

/// Decode a bounded number of frames (and their delays) from an animated GIF or WebP.
fn decode_animation_frames(bytes: &[u8]) -> Option<(Vec<egui::ColorImage>, Vec<u32>)> {
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return decode_gif_frames(bytes);
    }
    if is_animated_webp(bytes) {
        return decode_webp_frames(bytes);
    }
    None
}

fn decode_gif_frames(bytes: &[u8]) -> Option<(Vec<egui::ColorImage>, Vec<u32>)> {
    use image::{AnimationDecoder, ImageDecoder as _};
    let mut decoder = image::codecs::gif::GifDecoder::new(std::io::Cursor::new(bytes)).ok()?;
    let (width, height) = decoder.dimensions();
    if width == 0
        || height == 0
        || width > ANIM_DECODE_MAX_DIM
        || height > ANIM_DECODE_MAX_DIM
    {
        return None;
    }
    decoder
        .set_limits(decode_limits_for_max_dim(ANIM_DECODE_MAX_DIM))
        .ok()?;
    let mut images = Vec::new();
    let mut delays = Vec::new();
    for frame in decoder.into_frames().take(ANIM_MAX_FRAMES) {
        let Ok(frame) = frame else { break };
        let buffer = frame.buffer();
        if buffer.width() > ANIM_DECODE_MAX_DIM || buffer.height() > ANIM_DECODE_MAX_DIM {
            break;
        }
        let (numer, denom) = frame.delay().numer_denom_ms();
        let ms = numer.checked_div(denom).unwrap_or(0);
        delays.push(anim_delay(ms));
        images.push(anim_frame_color_image(buffer));
    }
    (images.len() > 1).then_some((images, delays))
}

/// Walk RIFF chunks: whether the WebP container declares an `ANIM` animation chunk.
fn is_animated_webp(bytes: &[u8]) -> bool {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return false;
    }
    let mut pos = 12usize;
    while pos + 8 <= bytes.len() {
        let fourcc = &bytes[pos..pos + 4];
        let size =
            u32::from_le_bytes([bytes[pos + 4], bytes[pos + 5], bytes[pos + 6], bytes[pos + 7]])
                as usize;
        if fourcc == b"ANIM" {
            return true;
        }
        pos = pos.saturating_add(8).saturating_add(size).saturating_add(size & 1);
    }
    false
}

/// Per-frame durations from the `ANMF` chunks of an animated WebP.
fn webp_frame_delays(bytes: &[u8]) -> Vec<u32> {
    let mut delays = Vec::new();
    let mut pos = 12usize;
    while pos + 8 <= bytes.len() {
        let fourcc = &bytes[pos..pos + 4];
        let size =
            u32::from_le_bytes([bytes[pos + 4], bytes[pos + 5], bytes[pos + 6], bytes[pos + 7]])
                as usize;
        let payload = pos + 8;
        if fourcc == b"ANMF" && size >= 16 && payload + size <= bytes.len() {
            let d = &bytes[payload + 12..payload + 15];
            let ms = u32::from(d[0]) | (u32::from(d[1]) << 8) | (u32::from(d[2]) << 16);
            delays.push(anim_delay(ms));
        }
        pos = payload.saturating_add(size).saturating_add(size & 1);
    }
    delays
}

fn decode_webp_frames(bytes: &[u8]) -> Option<(Vec<egui::ColorImage>, Vec<u32>)> {
    let pngs = webp_frames_to_png(bytes)?;
    let delays = webp_frame_delays(bytes);
    let mut images = Vec::new();
    for png in pngs.iter().take(ANIM_MAX_FRAMES) {
        let Some(img) = decode_image_bounded(png, ANIM_DECODE_MAX_DIM) else {
            continue;
        };
        images.push(anim_frame_color_image(&img.to_rgba8()));
    }
    if images.len() < 2 {
        return None;
    }
    let delays = (0..images.len())
        .map(|i| delays.get(i).copied().unwrap_or(ANIM_DEFAULT_DELAY_MS))
        .collect();
    Some((images, delays))
}

/// Extract the first [`ANIM_MAX_FRAMES`] WebP frames as PNG through the system ffmpeg.
fn webp_frames_to_png(bytes: &[u8]) -> Option<Vec<Vec<u8>>> {
    if !crate::media::is_ffmpeg_available() {
        return None;
    }
    let mut cmd = crate::media::ffmpeg_command();
    cmd.args(["-hide_banner", "-loglevel", "error", "-i", "pipe:0"])
        .args(["-vsync", "0", "-frames:v"])
        .arg(ANIM_MAX_FRAMES.to_string())
        .args(["-f", "image2pipe", "-vcodec", "png", "pipe:1"]);
    let out = crate::media::run_bounded_pipe_command(
        &mut cmd,
        Some(bytes),
        FFMPEG_TRANSCODE_TIMEOUT,
        MAX_TRANSCODE_PNG_BYTES,
    )?;
    let frames = split_png_stream(&out);
    (!frames.is_empty()).then(|| frames.into_iter().map(|f| f.to_vec()).collect())
}

/// Split concatenated PNG streams (ffmpeg `image2pipe` output) at their IEND boundaries.
fn split_png_stream(data: &[u8]) -> Vec<&[u8]> {
    const PNG_SIG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let mut frames = Vec::new();
    let mut pos = 0usize;
    while let Some(offset) = data
        .get(pos..)
        .and_then(|rest| rest.windows(8).position(|w| w == PNG_SIG))
    {
        let start = pos + offset;
        let mut cur = start + PNG_SIG.len();
        let mut end = None;
        while cur + 8 <= data.len() {
            let len = u32::from_be_bytes([
                data[cur],
                data[cur + 1],
                data[cur + 2],
                data[cur + 3],
            ]) as usize;
            let chunk_end = cur.saturating_add(12).saturating_add(len);
            if chunk_end > data.len() {
                break;
            }
            let is_end = &data[cur + 4..cur + 8] == b"IEND";
            cur = chunk_end;
            if is_end {
                end = Some(cur);
                break;
            }
        }
        let Some(end) = end else { break };
        frames.push(&data[start..end]);
        pos = end;
    }
    frames
}

#[cfg(test)]
mod animation_format_tests {
    use super::*;

    fn png_bytes(w: u32, h: u32) -> Vec<u8> {
        let mut out = Vec::new();
        image::DynamicImage::ImageRgba8(image::RgbaImage::new(w, h))
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    #[test]
    fn concatenated_png_frames_split_at_iend() {
        let mut stream = png_bytes(2, 2);
        stream.extend(png_bytes(3, 3));
        let frames = split_png_stream(&stream);
        assert_eq!(frames.len(), 2);
        assert_eq!(image::load_from_memory(frames[1]).unwrap().width(), 3);
    }

    #[test]
    fn gif_frames_are_decoded_with_delays() {
        let mut gif = Vec::new();
        {
            let mut enc = image::codecs::gif::GifEncoder::new(&mut gif);
            let frames = (0..3).map(|i| {
                let mut buf = image::RgbaImage::new(4, 4);
                buf.put_pixel(i, 0, image::Rgba([255, 0, 0, 255]));
                image::Frame::from_parts(
                    buf,
                    0,
                    0,
                    image::Delay::from_numer_denom_ms(100, 1),
                )
            });
            enc.encode_frames(frames).unwrap();
        }
        let (images, delays) = decode_gif_frames(&gif).unwrap();
        assert_eq!(images.len(), 3);
        assert_eq!(delays, vec![100, 100, 100]);
    }
}

#[cfg(test)]
mod video_thumb_decode_tests {
    use super::*;

    /// Encode a solid RGBA PNG of the given size.
    fn solid_png(width: u32, height: u32) -> Vec<u8> {
        let mut out = Vec::new();
        image::DynamicImage::ImageRgba8(image::RgbaImage::new(width, height))
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    /// CRC-32 (IEEE) as used by PNG chunks, computed bitwise for fixtures.
    fn png_chunk_crc(data: &[u8]) -> u32 {
        let mut crc: u32 = 0xFFFF_FFFF;
        for &byte in data {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }

    /// A tiny PNG whose IHDR claims 100000x100000 with a corrected CRC, so
    /// header readers see the claimed size while the body stays 2x2.
    fn claimed_huge_png() -> Vec<u8> {
        let mut png = solid_png(2, 2);
        png[16..20].copy_from_slice(&100_000u32.to_be_bytes());
        png[20..24].copy_from_slice(&100_000u32.to_be_bytes());
        let crc = png_chunk_crc(&png[12..29]);
        png[29..33].copy_from_slice(&crc.to_be_bytes());
        png
    }

    /// Fresh fixture directory under the test temp area.
    fn fixture_dir(tag: &str) -> std::path::PathBuf {
        let suffix = video_thumb_random_hex().expect("CSPRNG hex");
        let dir = std::env::temp_dir().join(format!("ctdozlite_{tag}_{suffix}"));
        std::fs::create_dir_all(&dir).expect("create fixture dir");
        dir
    }

    #[test]
    fn video_thumbnail_url_gate_table() {
        for allowed in [
            "https://cdn.example.com/videos/clip.mp4",
            "http://media.example.net/clip.mp4?token=1",
            "https://8.8.8.8/clip.mp4",
        ] {
            assert!(video_thumbnail_url_allowed(allowed), "{allowed}");
        }
        for denied in [
            "",
            "not-a-url",
            "file:///tmp/clip.mp4",
            "ftp://cdn.example.com/clip.mp4",
            "https://user:secret@cdn.example.com/clip.mp4",
            "http://127.0.0.1/clip.mp4",
            "http://10.0.0.5/clip.mp4",
            "http://192.168.1.20/clip.mp4",
            "http://[::1]/clip.mp4",
            "http://localhost/clip.mp4",
            "http://printer.local/clip.mp4",
            "http://2130706433/clip.mp4",
        ] {
            assert!(!video_thumbnail_url_allowed(denied), "{denied}");
        }
    }

    #[test]
    fn video_thumb_temp_path_inside_cache_dir_with_random_component() {
        let cache_dir = std::path::Path::new("/app-cache/media-cache-entry");
        let random_hex = "0123456789abcdef0123456789abcdef";
        let path = video_thumb_temp_path(cache_dir, random_hex);
        assert_eq!(path.parent(), Some(cache_dir));
        assert_eq!(
            path.file_name().and_then(|n| n.to_str()),
            Some("ctdozlite_vthumb_0123456789abcdef0123456789abcdef.bin")
        );
        assert!(!path.starts_with(std::env::temp_dir()));
        let other = video_thumb_temp_path(
            cache_dir,
            "fedcba9876543210fedcba9876543210",
        );
        assert_ne!(path, other);
        for value in [random_hex, "fedcba9876543210fedcba9876543210"] {
            assert_eq!(value.len(), 32);
            assert!(value
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        }
    }

    #[test]
    fn video_thumb_random_hex_has_expected_shape_and_varies() {
        let first = video_thumb_random_hex().expect("CSPRNG hex");
        let second = video_thumb_random_hex().expect("CSPRNG hex");
        for value in [&first, &second] {
            assert_eq!(value.len(), 32);
            assert!(value
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        }
        assert_ne!(first, second);
    }

    #[test]
    fn video_thumb_temp_commits_private_file_and_guard_removes_it() {
        let dir = fixture_dir("vthumb_temp_test");
        let (mut file, destination) =
            create_video_thumb_temp(&dir).expect("create private video temp");
        assert_eq!(destination.parent(), Some(dir.as_path()));
        assert!(!destination.starts_with(std::env::temp_dir().join("ctdozlite_vthumb")));
        file.write_all(b"video-bytes").expect("write video temp");
        file.commit().expect("commit video temp");
        assert_eq!(
            std::fs::read(&destination).expect("read video temp"),
            b"video-bytes".to_vec()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&destination)
                .expect("video temp metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let guard = TempVideoGuard(destination.clone());
        assert!(destination.is_file());
        drop(guard);
        assert!(!destination.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn header_gate_rejects_claimed_huge_png_before_decode() {
        let claimed = claimed_huge_png();
        assert_eq!(
            image_header_dimensions(&claimed, None),
            Some((100_000, 100_000))
        );
        assert!(image_header_exceeds_max_dim(&claimed, None, 2048));
        assert!(decode_image_with_fallback(
            &claimed,
            "https://cdn.example.invalid/clip.png",
            2048,
        )
        .is_none());
    }

    #[test]
    fn normal_png_accepted_within_cap_and_rejected_above_it() {
        let small = solid_png(8, 8);
        assert_eq!(image_header_dimensions(&small, None), Some((8, 8)));
        let (img, _) = decode_image_with_fallback(&small, "x.png", 2048)
            .expect("small png within cap");
        assert_eq!((img.width(), img.height()), (8, 8));
        let wide = solid_png(3000, 4);
        assert_eq!(image_header_dimensions(&wide, None), Some((3000, 4)));
        assert!(decode_image_with_fallback(&wide, "x.png", 2048).is_none());
        let (img, _) = decode_image_with_fallback(&wide, "x.png", 4096)
            .expect("3000px png within 4096 cap");
        assert_eq!((img.width(), img.height()), (3000, 4));
    }

    #[test]
    fn decode_limits_pair_dimension_cap_with_bounded_allocation() {
        let limits = decode_limits_for_max_dim(2048);
        assert_eq!(limits.max_image_width, Some(2048));
        assert_eq!(limits.max_image_height, Some(2048));
        assert_eq!(limits.max_alloc, Some(2048u64 * 2048 * 8));
        let copy_limits = decode_limits_for_max_dim(8000);
        assert_eq!(copy_limits.max_alloc, Some(8000u64 * 8000 * 8));
        assert!(copy_limits.max_alloc.unwrap() <= 512 * 1024 * 1024);
        let huge_limits = decode_limits_for_max_dim(1_000_000);
        assert_eq!(huge_limits.max_alloc, Some(512 * 1024 * 1024));
    }

    #[test]
    fn gif_canvas_above_decode_cap_is_rejected() {
        let mut gif = Vec::new();
        {
            let mut enc = image::codecs::gif::GifEncoder::new(&mut gif);
            let frames = (0..2).map(|_| {
                let buf = image::RgbaImage::new(2100, 2);
                image::Frame::from_parts(
                    buf,
                    0,
                    0,
                    image::Delay::from_numer_denom_ms(100, 1),
                )
            });
            enc.encode_frames(frames).unwrap();
        }
        assert!(decode_gif_frames(&gif).is_none());
    }
}


#[cfg(unix)]
fn is_executable_file(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable_file(_meta: &std::fs::Metadata) -> bool {
    true
}

/// Whether `program` resolves to an executable file on `PATH`. Checked before launching a
/// capture tool so a missing tool fails fast with an actionable notice instead of a silent no-op.
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn executable_in_path(program: &str) -> bool {
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    let is_executable = |path: &std::path::Path| {
        let Ok(meta) = std::fs::metadata(path) else {
            return false;
        };
        meta.is_file() && is_executable_file(&meta)
    };
    std::env::split_paths(&paths).any(|dir| {
        if is_executable(&dir.join(program)) {
            return true;
        }
        cfg!(windows) && is_executable(&dir.join(format!("{program}.exe")))
    })
}

fn push_capture_inbox(ctx: &egui::Context, item: crate::gui::messages::ScreenshotInbox) {
    crate::gui::messages::push_screenshot_inbox(item);
    ctx.request_repaint();
}

fn push_capture_notice(ctx: &egui::Context, msg: impl Into<String>) {
    push_capture_inbox(ctx, crate::gui::messages::ScreenshotInbox::Notice(msg.into()));
}

fn push_capture_snip(ctx: &egui::Context, rgba: image::RgbaImage) {
    push_capture_inbox(ctx, crate::gui::messages::ScreenshotInbox::Snip(rgba));
}

/// Cancel an in-flight Windows clipboard watch. Always false on other platforms.
pub(crate) fn cancel_screenshot_watch() -> bool {
    #[cfg(target_os = "windows")]
    {
        use std::sync::atomic::Ordering;
        if SCREENSHOT_WATCH_ACTIVE.load(Ordering::SeqCst) {
            SCREENSHOT_WATCH_CANCEL.store(true, Ordering::SeqCst);
            return true;
        }
    }
    false
}

pub(crate) fn capture_screen_interactive(gui_tx: crate::gui::GuiTx, ctx: egui::Context) {
    #[cfg(target_os = "windows")]
    {
        capture_screen_windows(&gui_tx, &ctx);
    }

    #[cfg(target_os = "macos")]
    {
        capture_screen_macos(&gui_tx, &ctx);
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        capture_screen_linux(&gui_tx, &ctx);
    }
}

#[cfg(not(target_os = "windows"))]
fn screenshot_temp_path() -> std::path::PathBuf {
    let now = crate::login::unix_now();
    std::env::temp_dir().join(format!("ctdozlite_screenshot_{now}.png"))
}

/// Read the capture tool's temp file, hand a decoded snip to the annotate modal, and clean up.
#[cfg(not(target_os = "windows"))]
fn finish_capture(
    gui_tx: &crate::gui::GuiTx,
    ctx: &egui::Context,
    tool: &str,
    temp_path: &std::path::Path,
    status: std::io::Result<std::process::ExitStatus>,
) {
    let captured = match status {
        Ok(st) if st.success() => std::fs::read(temp_path)
            .ok()
            .and_then(|bytes| image::load_from_memory(&bytes).ok())
            .map(|img| img.to_rgba8()),
        Err(err) => {
            let _ = std::fs::remove_file(temp_path);
            push_capture_notice(
                ctx,
                format!(
                    "Không mở được công cụ chụp màn hình {tool}: {err}. Hãy kiểm tra lại cài đặt của {tool}."
                ),
            );
            return;
        }
        _ => None,
    };
    let _ = std::fs::remove_file(temp_path);
    match captured {
        Some(rgba) => push_capture_snip(ctx, rgba),
        None => {
            let _ = gui_tx.send(crate::gui::GuiEvent::StatusUpdate(
                "Đã huỷ chụp màn hình".into(),
            ));
        }
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
const LINUX_SCREENSHOT_TOOLS: &[(&str, &[&str])] = &[
    ("flameshot", &["gui", "-r", "-p"]),
    ("gnome-screenshot", &["-a", "-f"]),
    ("spectacle", &["-b", "-r", "-o"]),
    ("scrot", &["-s"]),
];

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn capture_screen_linux(gui_tx: &crate::gui::GuiTx, ctx: &egui::Context) {
    let Some(&(tool, args)) = LINUX_SCREENSHOT_TOOLS
        .iter()
        .find(|(tool, _)| executable_in_path(tool))
    else {
        push_capture_notice(
            ctx,
            "Không tìm thấy công cụ chụp màn hình (flameshot, gnome-screenshot, spectacle, scrot). Hãy cài một trong số đó, ví dụ: sudo apt install flameshot",
        );
        return;
    };
    let temp_path = screenshot_temp_path();
    let status = std::process::Command::new(tool)
        .args(args)
        .arg(temp_path.to_str().unwrap_or_default())
        .status();
    finish_capture(gui_tx, ctx, tool, &temp_path, status);
}

#[cfg(target_os = "macos")]
fn capture_screen_macos(gui_tx: &crate::gui::GuiTx, ctx: &egui::Context) {
    let tool = "/usr/sbin/screencapture";
    if !std::path::Path::new(tool).exists() {
        push_capture_notice(
            ctx,
            "Không tìm thấy công cụ chụp màn hình macOS (screencapture). Hãy dùng Cmd+Shift+4 rồi dán ảnh bằng Ctrl+V.",
        );
        return;
    }
    let temp_path = screenshot_temp_path();
    let status = std::process::Command::new(tool)
        .args(["-i", "-x", temp_path.to_str().unwrap_or_default()])
        .status();
    finish_capture(gui_tx, ctx, "screencapture", &temp_path, status);
}

#[cfg(target_os = "windows")]
const CLIPBOARD_WATCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

#[cfg(target_os = "windows")]
const CLIPBOARD_WATCH_POLL: std::time::Duration = std::time::Duration::from_millis(200);

#[cfg(target_os = "windows")]
static SCREENSHOT_WATCH_ACTIVE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(target_os = "windows")]
static SCREENSHOT_WATCH_CANCEL: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(target_os = "windows")]
fn clipboard_sequence_number() -> u32 {
    #[link(name = "user32")]
    extern "system" {
        fn GetClipboardSequenceNumber() -> u32;
    }
    unsafe { GetClipboardSequenceNumber() }
}

#[cfg(target_os = "windows")]
fn capture_screen_windows(gui_tx: &crate::gui::GuiTx, ctx: &egui::Context) {
    use std::os::windows::process::CommandExt;
    if !executable_in_path("powershell") {
        push_capture_notice(
            ctx,
            "Không tìm thấy PowerShell để mở công cụ chụp màn hình Windows. Hãy mở Snipping Tool từ Start Menu hoặc cài từ Microsoft Store.",
        );
        return;
    }
    let before = clipboard_sequence_number();
    let status = std::process::Command::new("powershell")
        .args(["-NoProfile", "-Command", "Start-Process ms-screenclip:"])
        .creation_flags(0x0800_0000)
        .status();
    match status {
        Ok(st) if st.success() => {
            let _ = gui_tx.send(crate::gui::GuiEvent::StatusUpdate(
                "Đã mở công cụ chụp ảnh màn hình — ảnh chụp sẽ tự động được nhập".into(),
            ));
            watch_clipboard_snip(ctx, before);
        }
        _ => push_capture_notice(
            ctx,
            "Không mở được công cụ chụp màn hình Windows (ms-screenclip). Hãy thử mở Snipping Tool từ Start Menu hoặc cài lại từ Microsoft Store.",
        ),
    }
}

/// Bounded clipboard watch after a Windows snip: stops on import, timeout or cancel.
#[cfg(target_os = "windows")]
fn watch_clipboard_snip(ctx: &egui::Context, before: u32) {
    use std::sync::atomic::Ordering;
    SCREENSHOT_WATCH_CANCEL.store(false, Ordering::SeqCst);
    SCREENSHOT_WATCH_ACTIVE.store(true, Ordering::SeqCst);
    let deadline = std::time::Instant::now() + CLIPBOARD_WATCH_TIMEOUT;
    let mut last_seq = before;
    let mut imported = false;
    while std::time::Instant::now() < deadline {
        if SCREENSHOT_WATCH_CANCEL.load(Ordering::SeqCst) {
            break;
        }
        let seq = clipboard_sequence_number();
        if seq != last_seq {
            last_seq = seq;
            if let Some((path, _, _, _)) = crate::gui::messages::read_clipboard_image_to_png() {
                let rgba = std::fs::read(&path)
                    .ok()
                    .and_then(|bytes| image::load_from_memory(&bytes).ok())
                    .map(|img| img.to_rgba8());
                let _ = std::fs::remove_file(&path);
                if let Some(rgba) = rgba {
                    push_capture_snip(ctx, rgba);
                    imported = true;
                    break;
                }
            }
        }
        std::thread::sleep(CLIPBOARD_WATCH_POLL);
    }
    SCREENSHOT_WATCH_ACTIVE.store(false, Ordering::SeqCst);
    if !imported {
        if SCREENSHOT_WATCH_CANCEL.load(Ordering::SeqCst) {
            push_capture_notice(ctx, "Đã huỷ chờ ảnh chụp màn hình");
        } else {
            push_capture_notice(ctx, "Hết thời gian chờ ảnh chụp màn hình (30 giây)");
        }
    }
}

/// Shared reading of the active account database shown by the maintenance dialog.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DbMaintenanceState {
    pub uin: String,
    pub db_path: String,
    pub main_bytes: u64,
    pub wal_bytes: u64,
    pub shm_bytes: u64,
    pub page_count: i64,
    pub freelist_count: i64,
    pub page_size: i64,
    pub integrity: Option<String>,
    pub busy: bool,
    pub last_vacuum_reclaimed: Option<u64>,
    pub export_path: Option<String>,
}

impl DbMaintenanceState {
    /// Bytes the next `VACUUM` can return to the filesystem.
    pub fn reclaimable_bytes(&self) -> u64 {
        u64::try_from(self.freelist_count.max(0))
            .unwrap_or(0)
            .saturating_mul(u64::try_from(self.page_size.max(0)).unwrap_or(0))
    }

    /// Bytes currently allocated by the main database file's pages.
    pub fn allocated_bytes(&self) -> u64 {
        u64::try_from(self.page_count.max(0))
            .unwrap_or(0)
            .saturating_mul(u64::try_from(self.page_size.max(0)).unwrap_or(0))
    }
}

static DB_MAINTENANCE: std::sync::Mutex<Option<DbMaintenanceState>> =
    std::sync::Mutex::new(None);
static DB_MAINTENANCE_TOASTS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
static DB_MAINTENANCE_BUSY: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static WORKER_RUNTIME: std::sync::OnceLock<tokio::runtime::Handle> = std::sync::OnceLock::new();

const DB_MAINTENANCE_TOAST_CAP: usize = 8;

/// Latest maintenance reading for the dialog; a short lock, never I/O.
pub fn db_maintenance_state() -> Option<DbMaintenanceState> {
    DB_MAINTENANCE
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
}

/// Drain queued Vietnamese maintenance toasts for the toast overlay.
pub fn take_db_maintenance_toasts() -> Vec<String> {
    DB_MAINTENANCE_TOASTS
        .lock()
        .map(|mut toasts| std::mem::take(&mut *toasts))
        .unwrap_or_default()
}

fn push_db_maintenance_toast(message: String) {
    if let Ok(mut toasts) = DB_MAINTENANCE_TOASTS.lock() {
        if toasts.len() >= DB_MAINTENANCE_TOAST_CAP {
            toasts.remove(0);
        }
        toasts.push(message);
    }
}

fn update_db_maintenance(update: impl FnOnce(&mut DbMaintenanceState)) {
    if let Ok(mut guard) = DB_MAINTENANCE.lock() {
        update(guard.get_or_insert_with(DbMaintenanceState::default));
    }
}

fn apply_db_measurement(measured: DbMaintenanceState) {
    if let Ok(mut guard) = DB_MAINTENANCE.lock() {
        let mut next = measured;
        if let Some(old) = guard.as_ref() {
            next.busy = old.busy;
            if old.uin == next.uin {
                next.last_vacuum_reclaimed = old.last_vacuum_reclaimed;
                next.export_path = old.export_path.clone();
            }
        }
        *guard = Some(next);
    }
}

fn file_len(path: &str) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

/// Spawn one maintenance task on the worker runtime's blocking pool.
///
/// Returns `false` and queues a Vietnamese toast when another task is already
/// running or when no local worker runtime exists (remote viewer: the database
/// belongs to the daemon process).
fn spawn_db_maintenance(task: impl FnOnce() + Send + 'static) -> bool {
    if DB_MAINTENANCE_BUSY.swap(true, std::sync::atomic::Ordering::SeqCst) {
        push_db_maintenance_toast("Đang chạy tác vụ bảo trì, vui lòng chờ…".to_string());
        return false;
    }
    let Some(handle) = WORKER_RUNTIME.get() else {
        DB_MAINTENANCE_BUSY.store(false, std::sync::atomic::Ordering::SeqCst);
        push_db_maintenance_toast(
            "Chỉ khả dụng trên máy đang giữ cơ sở dữ liệu (chế độ cục bộ).".to_string(),
        );
        return false;
    };
    update_db_maintenance(|state| state.busy = true);
    drop(handle.spawn_blocking(move || {
        task();
        DB_MAINTENANCE_BUSY.store(false, std::sync::atomic::Ordering::SeqCst);
        update_db_maintenance(|state| state.busy = false);
    }));
    true
}

fn measure_db_maintenance(uin: &str) -> anyhow::Result<DbMaintenanceState> {
    crate::chat::with_account_storage_lock(|| {
        let db_path = crate::store::db_path_for_account(uin);
        let mut store = crate::store::MessageStore::open(&db_path)?;
        store.ensure_storage_owner(uin)?;
        let stats = store.page_stats()?;
        let integrity = store.integrity_check()?;
        Ok(DbMaintenanceState {
            uin: uin.to_string(),
            db_path: db_path.clone(),
            main_bytes: file_len(&db_path),
            wal_bytes: file_len(&format!("{db_path}-wal")),
            shm_bytes: file_len(&format!("{db_path}-shm")),
            page_count: stats.page_count,
            freelist_count: stats.freelist_count,
            page_size: stats.page_size,
            integrity: Some(integrity.summary()),
            ..DbMaintenanceState::default()
        })
    })
}

/// Read page counters, file sizes and the integrity result off the UI thread.
pub fn request_db_maintenance_stats(uin: &str) {
    let uin = uin.to_string();
    let _ = spawn_db_maintenance(move || match measure_db_maintenance(&uin) {
        Ok(measured) => apply_db_measurement(measured),
        Err(err) => push_db_maintenance_toast(format!(
            "⚠️ Không đọc được thông tin cơ sở dữ liệu: {err}"
        )),
    });
}

/// Run `VACUUM` off the UI thread under the per-account storage lock.
///
/// An integrity problem aborts before the rewrite, and a lock or I/O error only
/// queues a Vietnamese toast: no row is ever removed by this path.
pub fn request_db_vacuum(uin: &str) {
    let uin = uin.to_string();
    let _ = spawn_db_maintenance(move || {
        let outcome = crate::chat::with_account_storage_lock(
            || -> anyhow::Result<(crate::store::DbPageStats, crate::store::DbPageStats)> {
                let db_path = crate::store::db_path_for_account(&uin);
                let mut store = crate::store::MessageStore::open(&db_path)?;
                store.ensure_storage_owner(&uin)?;
                let integrity = store.integrity_check()?;
                if !integrity.is_healthy() {
                    anyhow::bail!("cơ sở dữ liệu có lỗi toàn vẹn: {}", integrity.summary());
                }
                let before = store.page_stats()?;
                store.vacuum()?;
                // VACUUM writes through the WAL; truncate it before measuring so
                // the after-stats describe the compacted file, not stale WAL pages.
                store.checkpoint_wal_truncate()?;
                let after = store.page_stats()?;
                Ok((before, after))
            },
        );
        match outcome {
            Ok((before, after)) => {
                let reclaimed = before
                    .reclaimable_bytes()
                    .saturating_sub(after.reclaimable_bytes());
                update_db_maintenance(|state| {
                    state.page_count = after.page_count;
                    state.freelist_count = after.freelist_count;
                    state.page_size = after.page_size;
                    state.last_vacuum_reclaimed = Some(reclaimed);
                });
                if reclaimed > 0 {
                    push_db_maintenance_toast(format!(
                        "✅ Đã nén cơ sở dữ liệu, giải phóng {}",
                        crate::storage_manager::format_bytes(reclaimed)
                    ));
                } else {
                    push_db_maintenance_toast(
                        "✅ Cơ sở dữ liệu đã gọn, không có trang trống cần giải phóng."
                            .to_string(),
                    );
                }
            }
            Err(err) => push_db_maintenance_toast(format!(
                "⚠️ Không nén được cơ sở dữ liệu: {err}"
            )),
        }
    });
}

/// One allowlisted diagnostics bundle input.
///
/// It deliberately holds no session, cookie, message body or database row:
/// adding a field here is the only way new content can reach the bundle.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiagnosticsInput {
    pub app_version: String,
    pub platform: String,
    pub trace_enabled: bool,
    pub db_main_bytes: u64,
    pub db_wal_bytes: u64,
    pub db_shm_bytes: u64,
    pub page_count: i64,
    pub freelist_count: i64,
    pub page_size: i64,
    pub integrity: String,
    /// Why the database could not be measured, empty when it could.
    pub db_error: String,
    pub error_log_lines: Vec<String>,
    pub crash_log_lines: Vec<String>,
}

/// Render the allowlisted diagnostics bundle text.
pub fn build_diagnostics_report(input: &DiagnosticsInput, generated_at_unix: i64) -> String {
    let reclaimable = u64::try_from(input.freelist_count.max(0))
        .unwrap_or(0)
        .saturating_mul(u64::try_from(input.page_size.max(0)).unwrap_or(0));
    let mut out = String::new();
    out.push_str("ctdozlite diagnostics\n");
    out.push_str(&format!("generated_at_unix: {generated_at_unix}\n"));
    out.push_str(&format!("app_version: {}\n", input.app_version));
    out.push_str(&format!("platform: {}\n", input.platform));
    out.push_str(&format!(
        "startup_trace: {}\n",
        if input.trace_enabled { "on" } else { "off" }
    ));
    out.push_str(&format!("db_main_bytes: {}\n", input.db_main_bytes));
    out.push_str(&format!("db_wal_bytes: {}\n", input.db_wal_bytes));
    out.push_str(&format!("db_shm_bytes: {}\n", input.db_shm_bytes));
    out.push_str(&format!("page_count: {}\n", input.page_count));
    out.push_str(&format!("freelist_count: {}\n", input.freelist_count));
    out.push_str(&format!("page_size: {}\n", input.page_size));
    out.push_str(&format!("reclaimable_bytes: {reclaimable}\n"));
    out.push_str(&format!("integrity_check: {}\n", input.integrity));
    if !input.db_error.is_empty() {
        out.push_str(&format!(
            "db_error: {}\n",
            crate::logger::redact_for_export(&input.db_error)
        ));
    }
    out.push_str("--- error log tail ---\n");
    for line in &input.error_log_lines {
        out.push_str(&crate::logger::redact_for_export(line));
        out.push('\n');
    }
    out.push_str("--- crash.log tail ---\n");
    for line in &input.crash_log_lines {
        out.push_str(&crate::logger::redact_for_export(line));
        out.push('\n');
    }
    out
}

fn build_and_write_diagnostics(uin: &str) -> anyhow::Result<std::path::PathBuf> {
    // Best effort: an unreadable database must still produce a bundle with the
    // log tails, with the measurement failure recorded inside it.
    let db_path = crate::store::db_path_for_account(uin);
    let (measured, db_error) = match measure_db_maintenance(uin) {
        Ok(measured) => (measured, String::new()),
        Err(err) => (
            DbMaintenanceState {
                uin: uin.to_string(),
                db_path: db_path.clone(),
                main_bytes: file_len(&db_path),
                wal_bytes: file_len(&format!("{db_path}-wal")),
                shm_bytes: file_len(&format!("{db_path}-shm")),
                ..DbMaintenanceState::default()
            },
            err.to_string(),
        ),
    };
    let trace_enabled = crate::chat::startup_trace::enabled();
    let input = DiagnosticsInput {
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        platform: format!("{} {}", std::env::consts::OS, std::env::consts::ARCH),
        trace_enabled,
        db_main_bytes: measured.main_bytes,
        db_wal_bytes: measured.wal_bytes,
        db_shm_bytes: measured.shm_bytes,
        page_count: measured.page_count,
        freelist_count: measured.freelist_count,
        page_size: measured.page_size,
        integrity: measured.integrity.unwrap_or_else(|| "unknown".to_string()),
        db_error,
        error_log_lines: crate::logger::error_tail_for_export(50),
        crash_log_lines: crate::logger::crash_log_tail(
            std::path::Path::new("crash.log"),
            40,
            8192,
        ),
    };
    let now = crate::login::unix_now();
    let report = build_diagnostics_report(&input, now);
    let path = std::env::current_dir()?.join(format!("diagnostics-{now}.txt"));
    crate::data_dir::write_private_atomic(&path, report.as_bytes())?;
    Ok(path)
}

/// Export the allowlisted diagnostics bundle off the UI thread.
pub fn request_diagnostics_export(uin: &str) {
    let uin = uin.to_string();
    let _ = spawn_db_maintenance(move || match build_and_write_diagnostics(&uin) {
        Ok(path) => {
            let shown = path.display().to_string();
            update_db_maintenance(|state| state.export_path = Some(shown.clone()));
            push_db_maintenance_toast(format!("📄 Đã xuất gói chẩn đoán: {shown}"));
        }
        Err(err) => push_db_maintenance_toast(format!(
            "⚠️ Không xuất được gói chẩn đoán: {err}"
        )),
    });
}

#[cfg(test)]
mod thread_flag_tests {
    use super::*;

    #[test]
    fn resp_error_code_reads_top_level_and_nested_payloads() {
        assert_eq!(resp_error_code(&serde_json::json!({})), None);
        assert_eq!(
            resp_error_code(&serde_json::json!({"error_code": 0})),
            None
        );
        assert_eq!(
            resp_error_code(&serde_json::json!({"error_code": 114})),
            Some(114)
        );
        assert_eq!(
            resp_error_code(&serde_json::json!({"error_code": "114"})),
            Some(114)
        );
        assert_eq!(
            resp_error_code(
                &serde_json::json!({"error_code": 0, "data": {"error_code": 7}})
            ),
            Some(7)
        );
        assert_eq!(
            resp_error_code(&serde_json::json!({"data": "{\"error_code\": 9}"})),
            Some(9)
        );
        assert_eq!(
            resp_error_code(&serde_json::json!({"data": "not-json"})),
            None
        );
        assert_eq!(
            resp_error_code(&serde_json::json!({"data": {"error_code": 0}})),
            None
        );
    }
}

#[cfg(test)]
mod streaming_download_tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    fn unique_temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ctdozlite_stream_test_{}_{}_{}",
            tag,
            std::process::id(),
            crate::login::unix_now()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn test_sink(owner: u64, name: &str) -> DownloadProgressSink {
        let (tx, _rx) = std::sync::mpsc::channel();
        DownloadProgressSink::new(
            owner,
            name.to_string(),
            crate::gui::GuiTx::new(tx, egui::Context::default()),
        )
    }

    #[test]
    fn parses_content_range_headers() {
        assert_eq!(
            parse_content_range("bytes 100-199/200"),
            Some((100, 199, Some(200)))
        );
        assert_eq!(parse_content_range("bytes 0-0/*"), Some((0, 0, None)));
        assert_eq!(parse_content_range("bytes 5-4/10"), None);
        assert_eq!(parse_content_range("items 0-1/2"), None);
        assert_eq!(parse_content_range("bytes 1-2"), None);
    }

    #[test]
    fn computes_percent_only_with_a_known_total() {
        assert_eq!(download_percent(0, None), None);
        assert_eq!(download_percent(5, Some(0)), None);
        assert_eq!(download_percent(50, Some(200)), Some(25));
        assert_eq!(download_percent(500, Some(200)), Some(100));
    }

    #[test]
    fn part_names_are_stable_per_url_and_distinct_across_urls() {
        let dir_a = normalized_download_dir("/tmp/downloads");
        let identity_a = download_identity("https://example/media/1", &dir_a, None);
        let a = part_file_name(&identity_a);
        assert_eq!(a, part_file_name(&identity_a));
        let identity_b = download_identity("https://example/media/2", &dir_a, None);
        assert_ne!(a, part_file_name(&identity_b));
        assert_eq!(
            a,
            format!("zalo-download-{}.part", crate::crypto::md5_hex(&identity_a))
        );
    }

    #[test]
    fn dedup_keys_normalize_dir_and_separate_backup_scopes() {
        let first = download_dedup_key("https://example/media/1", "/tmp/downloads/", None);
        let second = download_dedup_key("https://example/media/1", "/tmp/./downloads", None);
        assert_eq!(first, second);
        let parent =
            download_dedup_key("https://example/media/1", "/tmp/other/../downloads", None);
        assert_eq!(first, parent);
        let other_dir = download_dedup_key("https://example/media/1", "/tmp/other", None);
        assert_ne!(first, other_dir);
        let source = "backup-media:m1";
        let scope_a_gen1 = BackupMediaScope {
            account_id: "acct-a".to_string(),
            generation: 1,
            retired: Default::default(),
        };
        let scope_a_gen2 = BackupMediaScope {
            account_id: "acct-a".to_string(),
            generation: 2,
            retired: Default::default(),
        };
        let scope_b_gen1 = BackupMediaScope {
            account_id: "acct-b".to_string(),
            generation: 1,
            retired: Default::default(),
        };
        let backup_first = download_identity(source, "/tmp/downloads/", Some(&scope_a_gen1));
        let backup_plain_dir = download_identity(source, "/tmp/downloads", Some(&scope_a_gen1));
        assert_eq!(backup_first, backup_plain_dir);
        assert_ne!(
            backup_first,
            download_identity(source, "/tmp/downloads/", Some(&scope_a_gen2))
        );
        assert_ne!(
            backup_first,
            download_identity(source, "/tmp/downloads/", Some(&scope_b_gen1))
        );
        let backup_key_first =
            download_dedup_key(source, "/tmp/downloads/", Some(&scope_a_gen1));
        let backup_key_plain =
            download_dedup_key(source, "/tmp/downloads", Some(&scope_a_gen1));
        assert_eq!(backup_key_first, backup_key_plain);
        assert_ne!(
            backup_key_first,
            download_dedup_key(source, "/tmp/downloads/", Some(&scope_a_gen2))
        );
        assert_ne!(
            backup_key_first,
            download_dedup_key(source, "/tmp/downloads/", Some(&scope_b_gen1))
        );
    }

    #[test]
    fn length_mismatch_detects_short_and_long_bodies() {
        assert!(!download_length_mismatch(200, 0, None, Some(200), Some(200)));
        assert!(download_length_mismatch(100, 0, None, Some(200), Some(200)));
        assert!(download_length_mismatch(300, 0, None, Some(200), Some(200)));
        assert!(!download_length_mismatch(200, 100, Some(199), Some(200), Some(100)));
        assert!(download_length_mismatch(150, 100, Some(199), Some(200), Some(100)));
        assert!(!download_length_mismatch(50, 0, None, None, None));
    }

    #[test]
    fn registry_coalesces_one_key_and_frees_it_after_finish() {
        let key = "dedup-test-key".to_string();
        let first = downloads().admit(key.clone());
        let (owner, generation, ticket) = match first {
            DownloadAdmission::Started {
                id,
                generation,
                ticket,
            } => (id, generation, ticket),
            _ => panic!("first admission must start a transfer"),
        };
        let second = downloads().admit(key.clone());
        let alias = match second {
            DownloadAdmission::Coalesced { id, .. } => id,
            _ => panic!("second admission must coalesce"),
        };
        assert_ne!(owner, alias);
        downloads().cancel(alias);
        assert!(generation.check(ticket).is_err());
        assert_eq!(downloads().finish(owner), vec![owner, alias]);
        assert!(matches!(
            downloads().admit(key),
            DownloadAdmission::Started { .. }
        ));
    }

    #[tokio::test]
    async fn resume_appends_range_and_finalizes_the_partial_file() {
        let payload: Vec<u8> = (0..200_000).map(|i| (i % 253) as u8).collect();
        let half = payload.len() / 2;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_payload = payload.clone();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 4096];
            let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut req_buf).await;
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                server_payload.len()
            );
            sock.write_all(header.as_bytes()).await.unwrap();
            sock.write_all(&server_payload[..half]).await.unwrap();
            let _ = sock.shutdown().await;

            let (mut sock, _) = listener.accept().await.unwrap();
            let read = tokio::io::AsyncReadExt::read(&mut sock, &mut req_buf)
                .await
                .unwrap();
            let request = String::from_utf8_lossy(&req_buf[..read]).to_string();
            let range_start: usize = request
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("range: bytes=")
                        .and_then(|rest| rest.strip_suffix('-'))
                        .map(str::to_owned)
                })
                .expect("resume request must carry a Range header")
                .parse()
                .unwrap();
            assert!(range_start > 0, "resume must start after the partial bytes");
            let remaining = &server_payload[range_start..];
            let header = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                range_start,
                server_payload.len() - 1,
                server_payload.len(),
                remaining.len()
            );
            sock.write_all(header.as_bytes()).await.unwrap();
            sock.write_all(remaining).await.unwrap();
            let _ = sock.shutdown().await;
        });

        let dir = unique_temp_dir("resume");
        let client = reqwest::Client::new();
        let url = format!("http://{addr}/file.bin");
        let generation = crate::media_resources::RequestGeneration::default();
        let ticket = generation.capture();
        let mut sink = test_sink(1, "file.bin");
        let first = stream_download_with_resume(
            &client,
            &url,
            dir.clone(),
            DownloadTargetName::Fixed("file.bin".into()),
            &generation,
            ticket,
            &mut sink,
        )
        .await;
        assert!(first.is_err(), "truncated body must fail");
        let part_identity = download_identity(&url, &dir.to_string_lossy(), None);
        let part = dir.join(part_file_name(&part_identity));
        let partial_len = std::fs::metadata(&part).unwrap().len();
        assert!(
            partial_len > 0 && partial_len <= half as u64,
            "failed stream must keep its partial, got {partial_len}"
        );

        let second = stream_download_with_resume(
            &client,
            &url,
            dir.clone(),
            DownloadTargetName::Fixed("file.bin".into()),
            &generation,
            ticket,
            &mut sink,
        )
        .await
        .unwrap();
        assert_eq!(second.0, "file.bin");
        assert_eq!(std::fs::read(&second.1).unwrap(), payload);
        assert!(!part.exists(), "part file must be renamed into place");

        server.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ignored_range_restarts_cleanly_instead_of_appending() {
        let payload: Vec<u8> = (0..120_000).map(|i| (i % 251) as u8).collect();
        let half = payload.len() / 2;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_payload = payload.clone();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 4096];
            let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut req_buf).await;
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                server_payload.len()
            );
            sock.write_all(header.as_bytes()).await.unwrap();
            sock.write_all(&server_payload[..half]).await.unwrap();
            let _ = sock.shutdown().await;

            for attempt in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let read = tokio::io::AsyncReadExt::read(&mut sock, &mut req_buf)
                    .await
                    .unwrap();
                let request = String::from_utf8_lossy(&req_buf[..read]).to_string();
                if attempt == 0 {
                    assert!(
                        request.to_ascii_lowercase().contains("range:"),
                        "second attempt must ask for a range, got: {request}"
                    );
                }
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    server_payload.len()
                );
                sock.write_all(header.as_bytes()).await.unwrap();
                sock.write_all(&server_payload).await.unwrap();
                let _ = sock.shutdown().await;
            }
        });

        let dir = unique_temp_dir("range-ignored");
        let client = reqwest::Client::new();
        let url = format!("http://{addr}/file.bin");
        let generation = crate::media_resources::RequestGeneration::default();
        let ticket = generation.capture();
        let mut sink = test_sink(1, "file.bin");
        let first = stream_download_with_resume(
            &client,
            &url,
            dir.clone(),
            DownloadTargetName::Fixed("file.bin".into()),
            &generation,
            ticket,
            &mut sink,
        )
        .await;
        assert!(first.is_err(), "truncated body must fail");
        let second = stream_download_with_resume(
            &client,
            &url,
            dir.clone(),
            DownloadTargetName::Fixed("file.bin".into()),
            &generation,
            ticket,
            &mut sink,
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read(&second.1).unwrap(),
            payload,
            "a 200 answer must restart from zero, never append to the partial"
        );

        server.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cancelled_ticket_stops_before_the_request() {
        let dir = unique_temp_dir("cancel");
        let generation = crate::media_resources::RequestGeneration::default();
        let ticket = generation.capture();
        generation.cancel();
        let mut sink = test_sink(1, "file.bin");
        let res = stream_download_with_resume(
            &reqwest::Client::new(),
            "http://127.0.0.1:9/never",
            dir.clone(),
            DownloadTargetName::Fixed("file.bin".into()),
            &generation,
            ticket,
            &mut sink,
        )
        .await;
        assert_eq!(
            res.unwrap_err(),
            crate::storage_manager::DOWNLOAD_CANCELLED_MSG
        );
        assert!(std::fs::read_dir(&dir).unwrap().next().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Ensure a picked destination ends with [`crate::backup::OWN_BACKUP_EXTENSION`].
fn normalize_own_backup_dest(path: std::path::PathBuf) -> std::path::PathBuf {
    if path.extension().and_then(|ext| ext.to_str()) == Some(crate::backup::OWN_BACKUP_EXTENSION) {
        return path;
    }
    let mut name = path.into_os_string();
    name.push(".");
    name.push(crate::backup::OWN_BACKUP_EXTENSION);
    std::path::PathBuf::from(name)
}

/// Default own-backup filename suggested by the save dialog.
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn own_backup_default_dest() -> std::path::PathBuf {
    let name = format!(
        "ctdozlite-backup.{}.{}",
        crate::login::unix_now(),
        crate::backup::OWN_BACKUP_EXTENSION
    );
    std::env::current_dir()
        .unwrap_or_else(|_| std::path::PathBuf::from("."))
        .join(name)
}

/// Native save dialog for an own-backup destination. Blocking: call only
/// from a worker thread. Returns `None` on cancel or when no helper exists.
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn pick_own_backup_dest() -> Option<std::path::PathBuf> {
    let suggested = own_backup_default_dest();
    let suggested_text = suggested.display().to_string();
    let attempts: Vec<(&str, Vec<String>)> = vec![
        (
            "zenity",
            vec![
                "--file-selection".to_owned(),
                "--save".to_owned(),
                "--confirm-overwrite".to_owned(),
                format!("--filename={suggested_text}"),
            ],
        ),
        (
            "kdialog",
            vec![
                "--getsavefilename".to_owned(),
                suggested_text.clone(),
                format!("*.{}|Bản sao lưu ctdozlite", crate::backup::OWN_BACKUP_EXTENSION),
            ],
        ),
    ];
    for (prog, args) in &attempts {
        match std::process::Command::new(prog).args(args).output() {
            Ok(out) if out.status.success() => {
                let text = String::from_utf8_lossy(&out.stdout);
                let picked = text.trim();
                if picked.is_empty() {
                    return None;
                }
                return Some(normalize_own_backup_dest(std::path::PathBuf::from(
                    picked.lines().next().unwrap_or(picked),
                )));
            }
            Ok(out) if out.status.code() == Some(1) => return None,
            Ok(_) => continue,
            Err(_) => continue,
        }
    }
    None
}

/// Native save dialog for an own-backup destination (macOS). Blocking.
#[cfg(target_os = "macos")]
fn pick_own_backup_dest() -> Option<std::path::PathBuf> {
    let script = format!(
        "POSIX path of (choose file name default name \"ctdozlite-backup.{}\" prompt \"Chọn nơi lưu bản sao lưu\")",
        crate::backup::OWN_BACKUP_EXTENSION
    );
    let out = std::process::Command::new("osascript")
        .args(["-e", &script])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let picked = text.trim();
    (!picked.is_empty()).then(|| normalize_own_backup_dest(std::path::PathBuf::from(picked)))
}

/// Destination picker for an own-backup export (Windows fallback). Blocking.
///
/// The shared single-file picker only returns existing files, so on Windows
/// the user picks the target file to create/overwrite; the export then
/// replaces it atomically. A native save dialog here is a follow-up.
#[cfg(target_os = "windows")]
fn pick_own_backup_dest() -> Option<std::path::PathBuf> {
    super::attachments::pick_single_file().map(normalize_own_backup_dest)
}

fn load_backup_image(
    account: &str,
    media_id: &str,
    max_dim: u32,
) -> Result<egui::ColorImage, BackupImageError> {
    const MAX_FILE_BYTES: i64 = crate::backup::MAX_BACKUP_PREVIEW_BYTES as i64;
    if max_dim == 0 {
        return Err(BackupImageError::Transient);
    }
    let bytes: Vec<u8> = {
        let store = crate::store::MessageStore::open_for_backup_account(account)
            .map_err(|_| BackupImageError::Transient)?;
        store
            .conn
            .query_row(
                "SELECT CASE WHEN preview_data IS NOT NULL THEN
                     CASE WHEN length(preview_data)<=?2 THEN preview_data END
                 WHEN length(data)<=?2 THEN data END
                 FROM backup_media WHERE msg_id=?1",
                rusqlite::params![media_id, MAX_FILE_BYTES],
                |row| row.get::<_, Option<Vec<u8>>>(0),
            )
            .map_err(|error| match error {
                rusqlite::Error::QueryReturnedNoRows => BackupImageError::Permanent,
                _ => BackupImageError::Transient,
            })?
            .ok_or(BackupImageError::Permanent)?
    };
    let rgba = crate::backup::decode_backup_image(&bytes)
        .map_err(|_| BackupImageError::Permanent)?;
    let mut image = image::DynamicImage::ImageRgba8(rgba);
    if image.width() > max_dim || image.height() > max_dim {
        image = image.thumbnail(max_dim, max_dim);
    }
    let rgba = image.into_rgba8();
    let size = [rgba.width() as usize, rgba.height() as usize];
    Ok(egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()))
}

fn save_backup_media(
    scope: &BackupMediaScope,
    msg_id: &str,
    file_name: &str,
    dir: &std::path::Path,
    generation: &crate::media_resources::RequestGeneration,
    ticket: u64,
) -> Result<(String, String), String> {
    if !scope.is_current() {
        return Err("Tài khoản đã thay đổi".into());
    }
    generation
        .check(ticket)
        .map_err(|_| crate::storage_manager::DOWNLOAD_CANCELLED_MSG.to_string())?;
    let store = crate::store::MessageStore::open_for_backup_account(&scope.account_id)
        .map_err(|_| "Không thể mở dữ liệu cục bộ".to_string())?;
    let extension: String = store
        .conn
        .query_row(
            "SELECT extension FROM backup_media WHERE msg_id=?1",
            [msg_id],
            |r| r.get(0),
        )
        .map_err(|_| "Không tìm thấy tệp đã khôi phục".to_string())?;
    let mut name = crate::chat::resolve_attachment_file_name(Some(file_name), file_name, "");
    if std::path::Path::new(&name).extension().is_none()
        && extension.bytes().all(|b| b.is_ascii_alphanumeric())
        && extension.len() <= 8
    {
        name.push('.');
        name.push_str(&extension);
    }
    if generation.check(ticket).is_err() {
        return Err(crate::storage_manager::DOWNLOAD_CANCELLED_MSG.to_string());
    }
    let (mut file, chosen, dest) =
        crate::storage_manager::create_unique_file_atomic(dir, &name)?;
    if generation.check(ticket).is_err() {
        drop(file);
        let _ = std::fs::remove_file(&dest);
        return Err(crate::storage_manager::DOWNLOAD_CANCELLED_MSG.to_string());
    }
    if crate::backup::copy_backup_media(&store, msg_id, &mut file)
        .and_then(|_| file.sync_all().map_err(Into::into))
        .is_err()
    {
        drop(file);
        let _ = std::fs::remove_file(&dest);
        return Err("Không thể lưu tệp đã khôi phục".to_string());
    }
    if generation.check(ticket).is_err() {
        drop(file);
        let _ = std::fs::remove_file(&dest);
        return Err(crate::storage_manager::DOWNLOAD_CANCELLED_MSG.to_string());
    }
    Ok((chosen, dest.to_string_lossy().into_owned()))
}

async fn download_print_image_bytes(
    client: &reqwest::Client,
    url: &str,
) -> Result<Vec<u8>, String> {
    let mut resp = match crate::chat::fetch_sender_url_manual_redirects(
        client,
        url,
        std::time::Duration::from_secs(35),
        &[],
    )
    .await
    {
        Ok(resp) => resp,
        Err(crate::chat::SenderFetchError::Blocked) => {
            return Err("Liên kết ảnh không an toàn để tải".to_string());
        }
        Err(crate::chat::SenderFetchError::TimedOut) => {
            return Err("Không thể tải ảnh: hết thời gian chờ".to_string());
        }
        Err(crate::chat::SenderFetchError::Transport(e)) => {
            return Err(format!("Không thể tải ảnh: {e}"));
        }
    };
    if !resp.status().is_success() {
        return Err(format!("Máy chủ trả về mã HTTP {}", resp.status()));
    }
    if resp
        .content_length()
        .is_some_and(|len| len > crate::image_print::MAX_PRINT_IMAGE_BYTES as u64)
    {
        return Err("Ảnh vượt quá kích thước tối đa để in (32 MiB)".to_string());
    }
    let cap = resp
        .content_length()
        .map(|len| len.min(crate::image_print::MAX_PRINT_IMAGE_BYTES as u64) as usize)
        .unwrap_or(0);
    let mut buf = Vec::with_capacity(cap);
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("Lỗi đọc dữ liệu ảnh: {e}"))?
    {
        if buf.len().saturating_add(chunk.len()) > crate::image_print::MAX_PRINT_IMAGE_BYTES {
            return Err("Ảnh vượt quá kích thước tối đa để in (32 MiB)".to_string());
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

fn read_backup_print_image_bytes(
    scope: &BackupMediaScope,
    msg_id: &str,
) -> Result<Vec<u8>, String> {
    if !scope.is_current() {
        return Err("Tài khoản đã thay đổi".to_string());
    }
    let max_bytes = crate::image_print::MAX_PRINT_IMAGE_BYTES as i64;
    let store = crate::store::MessageStore::open_for_backup_account(&scope.account_id)
        .map_err(|_| "Không thể mở dữ liệu sao lưu cục bộ".to_string())?;
    store
        .conn
        .query_row(
            "SELECT CASE
                WHEN data IS NOT NULL AND length(data) <= ?2 THEN data
                WHEN preview_data IS NOT NULL AND length(preview_data) <= ?2 THEN preview_data
             END FROM backup_media WHERE msg_id=?1",
            rusqlite::params![msg_id, max_bytes],
            |row| row.get::<_, Option<Vec<u8>>>(0),
        )
        .map_err(|_| "Không tìm thấy ảnh trong bản sao lưu".to_string())?
        .ok_or_else(|| "Ảnh sao lưu vượt quá giới hạn hoặc trống".to_string())
}

async fn load_single_print_source(
    client: &reqwest::Client,
    target: &str,
    backup_scope: &std::sync::Arc<BackupMediaScope>,
) -> Result<Vec<u8>, String> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return Err("Thiếu đường dẫn ảnh để in".to_string());
    }
    if let Some(id) = trimmed.strip_prefix("backup-media:") {
        let scope = std::sync::Arc::clone(backup_scope);
        let id = id.to_owned();
        return tokio::task::spawn_blocking(move || read_backup_print_image_bytes(&scope, &id))
            .await
            .map_err(|e| format!("Lỗi đọc ảnh sao lưu: {e}"))?;
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        if !crate::chat::is_safe_external_image_url(trimmed) {
            return Err("Liên kết ảnh không an toàn để tải".to_string());
        }
        return download_print_image_bytes(client, trimmed).await;
    }
    let local_url = if trimmed.starts_with("local://") {
        trimmed.to_owned()
    } else {
        format!("local://{trimmed}")
    };
    let Some(path) = allowed_local_media_path(&local_url) else {
        return Err("Đường dẫn ảnh cục bộ không nằm trong thư mục ứng dụng".to_string());
    };
    tokio::task::spawn_blocking(move || {
        let meta = std::fs::metadata(&path).map_err(|e| format!("Không thể đọc tệp ảnh: {e}"))?;
        if meta.len() > crate::image_print::MAX_PRINT_IMAGE_BYTES as u64 {
            return Err("Tệp ảnh vượt quá giới hạn 32 MiB để in".to_string());
        }
        std::fs::read(&path).map_err(|e| format!("Không thể đọc tệp ảnh: {e}"))
    })
    .await
    .map_err(|e| format!("Lỗi đọc tệp ảnh: {e}"))?
}

async fn load_printable_image_payload(
    client: &reqwest::Client,
    url: &str,
    fallback_url: Option<&str>,
    backup_scope: &std::sync::Arc<BackupMediaScope>,
) -> Result<(std::sync::Arc<Vec<u8>>, (u32, u32), egui::ColorImage), String> {
    let primary_res = load_single_print_source(client, url, backup_scope).await;
    let raw_bytes = match primary_res {
        Ok(bytes) => bytes,
        Err(primary_err) => {
            let Some(fb) = fallback_url.map(str::trim).filter(|s| !s.is_empty() && *s != url.trim())
            else {
                return Err(primary_err);
            };
            load_single_print_source(client, fb, backup_scope)
                .await
                .map_err(|_| primary_err)?
        }
    };

    tokio::task::spawn_blocking(move || {
        let rgba = crate::image_print::decode_printable_image(&raw_bytes)?;
        let dims = rgba.dimensions();
        let preview_dyn = if dims.0 > 1200 || dims.1 > 1200 {
            image::DynamicImage::ImageRgba8(rgba).thumbnail(1200, 1200)
        } else {
            image::DynamicImage::ImageRgba8(rgba)
        };
        let preview_rgba = preview_dyn.into_rgba8();
        let size = [preview_rgba.width() as usize, preview_rgba.height() as usize];
        let color_img = egui::ColorImage::from_rgba_unmultiplied(size, preview_rgba.as_raw());
        Ok((std::sync::Arc::new(raw_bytes), dims, color_img))
    })
    .await
    .map_err(|e| format!("Lỗi giải mã ảnh để in: {e}"))?
}

/// Loads the photo-editor source through the print source loader, then decodes
/// the full RGBA image and rejects it when it exceeds the editor pixel cap.
///
/// Primary and fallback handling mirrors [`load_printable_image_payload`]:
/// a scope-checked backup-media or bounded HTTP download, with the primary
/// error reported when no usable fallback exists.
async fn load_photo_editor_source(
    client: &reqwest::Client,
    url: &str,
    fallback_url: Option<&str>,
    backup_scope: &std::sync::Arc<BackupMediaScope>,
) -> Result<image::RgbaImage, String> {
    let primary_res = load_single_print_source(client, url, backup_scope).await;
    let raw_bytes = match primary_res {
        Ok(bytes) => bytes,
        Err(primary_err) => {
            let Some(fb) = fallback_url.map(str::trim).filter(|s| !s.is_empty() && *s != url.trim())
            else {
                return Err(primary_err);
            };
            load_single_print_source(client, fb, backup_scope)
                .await
                .map_err(|_| primary_err)?
        }
    };

    tokio::task::spawn_blocking(move || {
        let rgba = crate::image_print::decode_printable_image(&raw_bytes)?;
        if super::messages::photo_editor_pixels_exceed_cap(rgba.width(), rgba.height()) {
            return Err("Ảnh quá lớn để chỉnh sửa".to_string());
        }
        Ok(rgba)
    })
    .await
    .map_err(|e| format!("Lỗi giải mã ảnh để chỉnh sửa: {e}"))?
}

fn export_print_page_png_blocking(
    image_bytes: &[u8],
    doc_name: &str,
    options: &crate::image_print::PrintOptions,
    download_dir: &str,
) -> Result<(String, String), String> {
    use std::io::Write;

    let rgba = crate::image_print::decode_printable_image(image_bytes)?;
    let png_bytes = crate::image_print::render_page_png_bytes(
        &rgba,
        options,
        options.quality.render_dpi(),
    )?;
    let target_dir = crate::storage_manager::ensure_user_download_dir(download_dir)?;

    let stem_raw: String = doc_name
        .trim()
        .trim_end_matches(|c: char| c == '.' || c.is_whitespace())
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .take(48)
        .collect();
    let clean_stem = stem_raw.trim_matches(|c: char| c == '_' || c == '.' || c.is_whitespace());
    let base_name = if clean_stem.is_empty() {
        "trang_in".to_string()
    } else {
        clean_stem.to_string()
    };
    let suggested = format!("print_{base_name}.png");

    let (mut file, final_name, dest_path) =
        crate::storage_manager::create_unique_file_atomic(&target_dir, &suggested)?;
    if let Err(e) = file.write_all(&png_bytes).and_then(|()| file.flush()) {
        drop(file);
        let _ = std::fs::remove_file(&dest_path);
        return Err(format!("Không thể lưu tệp trang in PNG: {e}"));
    }

    Ok((final_name, dest_path.display().to_string()))
}

#[cfg(test)]
mod cache_provenance_tests {
    use super::*;

    #[test]
    fn provenance_sidecar_sits_beside_the_cached_image() {
        let path = std::path::Path::new("/tmp/cache/avt_abc.png");
        assert_eq!(
            cache_provenance_path(path),
            std::path::PathBuf::from("/tmp/cache/avt_abc.url")
        );
    }

    const AVATAR_V1: &str = "https://cdn.example.com/abc123456789.jpg?time=100";
    const AVATAR_V2: &str = "https://cdn.example.com/abc123456789.jpg?time=200";
    const OTHER_AVATAR: &str = "https://cdn.example.com/fff987654321.jpg?time=999";

    #[test]
    fn rotated_token_marks_cached_avatar_stale_only_when_newer() {
        assert!(cached_avatar_source_is_stale(Some(AVATAR_V1), AVATAR_V2));
        assert!(!cached_avatar_source_is_stale(Some(AVATAR_V2), AVATAR_V1));
        assert!(!cached_avatar_source_is_stale(Some(AVATAR_V2), AVATAR_V2));
        assert!(!cached_avatar_source_is_stale(
            Some(AVATAR_V1),
            "local:///tmp/ava.png"
        ));
        assert!(!cached_avatar_source_is_stale(Some(AVATAR_V1), OTHER_AVATAR));
    }

    #[test]
    fn different_cdn_spelling_of_the_same_file_compares_by_signature() {
        let alt_spelling = "https://s160.avatar.example.com/abc123456789.jpg?key=z&time=200";
        assert!(cached_avatar_source_is_stale(
            Some("https://s120.avatar.example.com/abc123456789.jpg?time=100"),
            alt_spelling
        ));
    }

    #[test]
    fn preexisting_cache_without_sidecar_is_stale_when_url_has_time_token() {
        assert!(cached_avatar_source_is_stale(None, AVATAR_V2));
        assert!(cached_avatar_source_is_stale(Some(""), AVATAR_V2));
        assert!(!cached_avatar_source_is_stale(
            None,
            "https://cdn.example.com/abc123456789.jpg"
        ));
    }

    #[test]
    fn concurrent_install_is_dropped_only_for_a_non_older_source() {
        assert!(provenance_blocks_install(Some(AVATAR_V2), AVATAR_V1));
        assert!(!provenance_blocks_install(Some(AVATAR_V1), AVATAR_V2));
        assert!(!provenance_blocks_install(Some(AVATAR_V1), AVATAR_V1));
        assert!(!provenance_blocks_install(None, AVATAR_V1));
        assert!(!provenance_blocks_install(Some(AVATAR_V1), "local:///tmp/ava.png"));
        assert!(provenance_blocks_install(Some(OTHER_AVATAR), AVATAR_V2));
    }
}

#[cfg(test)]
mod outbox_tests {
    use super::*;

    #[test]
    fn retry_keeps_the_stored_client_id() {
        assert_eq!(send_client_id(Some("1234567890123")), 1_234_567_890_123);
        assert!(send_client_id(Some("not-a-number")) > 0);
        assert!(send_client_id(None) > 0);
    }

    #[test]
    fn outbox_db_requires_a_safe_account_id() {
        assert!(outbox_db("").is_none());
        assert!(outbox_db("../escape").is_none());
    }

    #[test]
    fn quote_and_forward_outbox_keys_keep_message_identity() {
        let quoted = ChatMessage {
            id: "m1".into(),
            ts: 5,
            ..Default::default()
        };
        assert_eq!(quote_outbox_key(&quoted, "hi"), "[quote m1 5] hi");
        assert_ne!(quote_outbox_key(&quoted, "hi"), quote_outbox_key(&quoted, "bye"));

        let msg = ChatMessage {
            id: "m2".into(),
            ts: 7,
            text: "hi".into(),
            ..Default::default()
        };
        assert_eq!(forward_outbox_key(&msg), "[forward m2 7] hi");
    }

    /// Stored retry keys parse back to their identity and body; plain text stays plain.
    #[test]
    fn outbox_retry_key_parses_quote_and_forward_keys() {
        assert_eq!(
            parse_outbox_retry_key("[quote m1 5] hi there"),
            Some(OutboxRetryKey::Quote {
                quoted_id: "m1".into(),
                quoted_ts: 5,
                body: "hi there".into(),
            })
        );
        assert_eq!(
            parse_outbox_retry_key("[forward m2 7] hi"),
            Some(OutboxRetryKey::Forward {
                source_id: "m2".into(),
                source_ts: 7,
                body: "hi".into(),
            })
        );
        assert_eq!(parse_outbox_retry_key("plain body"), None);
        assert_eq!(parse_outbox_retry_key("[quote m1 soon] hi"), None);
        assert_eq!(parse_outbox_retry_key("[quote  5] hi"), None);
    }

    /// Edit keys round-trip and only the recalled form is plain-resendable.
    #[test]
    fn edit_outbox_keys_parse_and_pending_is_never_plain_resendable() {
        let old = ChatMessage {
            id: "m9".into(),
            ts: 42,
            text: "cũ".into(),
            ..Default::default()
        };
        let pending = edit_pending_outbox_key(&old, "mới");
        assert_eq!(pending, "[edit-pending m9 42] mới");
        assert_eq!(
            parse_outbox_retry_key(&pending),
            Some(OutboxRetryKey::EditPending {
                old_id: "m9".into(),
                old_ts: 42,
                body: "mới".into(),
            })
        );
        assert!(is_edit_pending_outbox_text(&pending));
        let recalled = edit_recalled_outbox_key(&old, "mới");
        assert_eq!(recalled, "[edit-recalled m9 42] mới");
        assert_eq!(
            parse_outbox_retry_key(&recalled),
            Some(OutboxRetryKey::EditRecalled {
                old_id: "m9".into(),
                old_ts: 42,
                body: "mới".into(),
            })
        );
        assert!(!is_edit_pending_outbox_text(&recalled));
        assert!(!is_edit_pending_outbox_text("mới"));
    }

    /// Only a failed recall aborts the edit; a settled recall proceeds to send.
    #[test]
    fn edit_recall_decision_aborts_only_on_recall_failure() {
        assert_eq!(
            edit_recall_decision(true),
            EditRecallDecision::Abort,
            "a rejected recall must stop the edit before any send"
        );
        assert_eq!(
            edit_recall_decision(false),
            EditRecallDecision::Proceed,
            "a completed or skipped recall proceeds to the replacement send"
        );
    }

    /// Recall failure deletes the staged row; after a recorded recall a failed
    /// send keeps the recalled row claimable under the same client id.
    #[tokio::test]
    async fn edit_outbox_row_lifecycle_aborts_on_recall_failure_and_retries_after_recall() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("edit-outbox.db").to_string_lossy().to_string();
        let old = ChatMessage {
            id: "m9".into(),
            ts: 42,
            text: "cũ".into(),
            ..Default::default()
        };
        let staged = |cli: &str| crate::store::PendingSend {
            thread_id: "thread-1".into(),
            kind: crate::store::PendingSendKind::Text,
            text: edit_pending_outbox_key(&old, "mới"),
            cli_msg_id: cli.into(),
            ..Default::default()
        };
        outbox_begin(Some(&db), staged("555")).await;
        outbox_finish(Some(&db), "555", None).await;
        let after_abort = outbox_store(db.clone(), |store| {
            store.failed_pending_sends_for_thread("thread-1")
        })
        .await
        .expect("rows list after abort");
        assert!(after_abort.is_empty(), "recall failure removes the staged row");
        let claim_after_abort = outbox_store(db.clone(), |store| {
            store.claim_pending_send_for_retry_by_client_id("thread-1", "555")
        })
        .await
        .flatten();
        assert!(
            claim_after_abort.is_none(),
            "an aborted edit can never be flushed as plain text"
        );

        outbox_begin(Some(&db), staged("556")).await;
        outbox_mark_edit_recalled(
            Some(&db),
            "556",
            &edit_recalled_outbox_key(&old, "mới"),
        )
        .await;
        outbox_finish(Some(&db), "556", Some("boom")).await;
        let failed = outbox_store(db.clone(), |store| {
            store.failed_pending_sends_for_thread("thread-1")
        })
        .await
        .expect("failed rows list after send failure");
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].cli_msg_id, "556");
        assert_eq!(failed[0].text, "[edit-recalled m9 42] mới");
        assert_eq!(failed[0].error, "boom");
        let claimed = outbox_store(db.clone(), |store| {
            store.claim_pending_send_for_retry_by_client_id("thread-1", "556")
        })
        .await
        .flatten()
        .expect("the recalled row is claimable for retry");
        assert_eq!(
            claimed.cli_msg_id, "556",
            "the retry reuses the staged client id"
        );
        assert_eq!(claimed.text, "[edit-recalled m9 42] mới");
        let claimed_again = outbox_store(db, |store| {
            store.claim_pending_send_for_retry_by_client_id("thread-1", "556")
        })
        .await
        .flatten();
        assert!(claimed_again.is_none(), "one retry claim owns the row");
    }

    /// A forward marker round-trips through a surfaced Failed bubble.
    #[test]
    fn forward_source_marker_round_trips_through_bubble() {
        let bubble = ChatMessage {
            history_source: Some(forward_source_marker("m2", 7)),
            ..Default::default()
        };
        assert_eq!(
            forward_source_from_bubble(&bubble),
            Some(("m2".to_string(), 7))
        );
        assert_eq!(
            forward_source_from_bubble(&ChatMessage::default()),
            None
        );
    }

    #[tokio::test]
    async fn outbox_begin_and_finish_track_one_text_attempt() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("outbox.db").to_string_lossy().to_string();
        let key = "[quote m1 5] hi";
        let row = crate::store::PendingSend {
            thread_id: "thread-1".into(),
            kind: crate::store::PendingSendKind::Text,
            text: key.into(),
            cli_msg_id: "123".into(),
            ..Default::default()
        };
        outbox_begin(Some(&db), row).await;
        outbox_finish(Some(&db), "123", Some("boom")).await;
        let failed = outbox_store(db.clone(), move |store| {
            store.failed_pending_sends_for_thread("thread-1")
        })
        .await
        .expect("failed row is kept for retry");
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].cli_msg_id, "123");
        assert_eq!(failed[0].error, "boom");

        outbox_finish(Some(&db), "123", None).await;
        let cleared = outbox_store(db, |store| {
            store.failed_pending_sends_for_thread("thread-1")
        })
        .await
        .expect("cleared rows still list");
        assert!(cleared.is_empty(), "success clears the row");
    }
}

#[cfg(test)]
mod thread_list_index_tests {
    use super::*;

    fn thread(id: &str) -> Thread {
        Thread {
            id: id.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn thread_positions_match_naive_find_for_10k_updates() {
        let mut list: Vec<Thread> = Vec::new();
        let mut positions = ThreadPositions::from_list(&list);
        for i in 0..10_000usize {
            let id = format!("t{}", (i * 37) % 4001);
            let naive = list.iter().position(|t| t.id == id);
            if i % 100 == 0 {
                assert_eq!(positions.get(&id), naive, "step {i}");
            }
            if naive.is_none() {
                positions.push(&mut list, thread(&id));
            }
        }
        let ids: Vec<&str> = list.iter().map(|t| t.id.as_str()).collect();
        let mut distinct = std::collections::HashSet::new();
        for id in &ids {
            assert!(distinct.insert(*id), "duplicate id {id} in indexed list");
        }
        let expected: std::collections::HashSet<String> = (0..10_000usize)
            .map(|i| format!("t{}", (i * 37) % 4001))
            .collect();
        assert_eq!(distinct.len(), expected.len());
        assert_eq!(ids.len(), expected.len());
    }

    #[test]
    fn thread_positions_keep_first_occurrence_for_duplicate_ids() {
        let mut list = vec![thread("a"), thread("b"), thread("a")];
        let mut positions = ThreadPositions::from_list(&list);
        assert_eq!(positions.get("a"), Some(0));
        assert_eq!(positions.get("b"), Some(1));
        positions.push(&mut list, thread("a"));
        assert_eq!(positions.get("a"), Some(0));
        assert_eq!(list.len(), 4);
    }
}

#[cfg(test)]
mod db_maintenance_tests {
    use super::*;

    fn sample_input() -> DiagnosticsInput {
        DiagnosticsInput {
            app_version: "1.2.3".into(),
            platform: "linux x86_64".into(),
            trace_enabled: true,
            db_main_bytes: 4096,
            db_wal_bytes: 128,
            db_shm_bytes: 64,
            page_count: 10,
            freelist_count: 3,
            page_size: 4096,
            integrity: "ok".into(),
            db_error: String::new(),
            error_log_lines: vec!["ctx: boom".into()],
            crash_log_lines: vec!["[1] PANIC: nope".into()],
        }
    }

    #[test]
    fn diagnostics_report_contains_the_allowlisted_fields() {
        let report = build_diagnostics_report(&sample_input(), 42);
        for expected in [
            "generated_at_unix: 42",
            "app_version: 1.2.3",
            "platform: linux x86_64",
            "startup_trace: on",
            "db_main_bytes: 4096",
            "db_wal_bytes: 128",
            "db_shm_bytes: 64",
            "page_count: 10",
            "freelist_count: 3",
            "page_size: 4096",
            "reclaimable_bytes: 12288",
            "integrity_check: ok",
            "ctx: boom",
            "[1] PANIC: nope",
        ] {
            assert!(report.contains(expected), "missing {expected}");
        }
        assert!(!report.contains("session.json"));
        assert!(!report.contains("cookie"));
    }

    #[test]
    fn diagnostics_report_redacts_secret_values_in_log_lines() {
        let mut input = sample_input();
        input.error_log_lines = vec!["login zpw_sek=supersecret cookie=abc".into()];
        input.crash_log_lines = vec!["token another-secret".into()];
        let report = build_diagnostics_report(&input, 7);
        assert!(!report.contains("supersecret"));
        assert!(!report.contains("abc"));
        assert!(!report.contains("another-secret"));
        assert!(report.contains("zpw_sek=[redacted]"));
    }

    #[test]
    fn diagnostics_report_carries_a_database_error_but_still_writes_log_tails() {
        let mut input = sample_input();
        input.db_error = "unable to open database file".into();
        let report = build_diagnostics_report(&input, 9);
        assert!(report.contains("db_error: unable to open database file"));
        assert!(report.contains("ctx: boom"));
        assert!(report.contains("[1] PANIC: nope"));
    }

    #[test]
    fn maintenance_state_derives_reclaimable_and_allocated_bytes() {
        let state = DbMaintenanceState {
            page_count: 10,
            freelist_count: 3,
            page_size: 4096,
            ..DbMaintenanceState::default()
        };
        assert_eq!(state.reclaimable_bytes(), 12_288);
        assert_eq!(state.allocated_bytes(), 40_960);
    }

    #[test]
    fn maintenance_without_worker_runtime_reports_local_only() {
        let _ = take_db_maintenance_toasts();
        request_db_maintenance_stats("123");
        let toasts = take_db_maintenance_toasts();
        assert!(toasts.iter().any(|toast| toast.contains("cục bộ")));
    }
}

#[cfg(test)]
mod sender_fetch_local_tests {
    use super::*;

    #[test]
    fn local_media_path_allows_only_app_cache_and_media_trees() {
        let roots = [
            std::path::PathBuf::from("/data/cache"),
            std::path::PathBuf::from("/data/media"),
        ];
        for path in [
            "/data/cache/avt_abc.png",
            "/data/cache/123/thumb_x.png",
            "/data/media/123/Photos/p.jpg",
            "/data/cache/../media/123/p.jpg",
        ] {
            assert!(
                local_media_path_within(std::path::Path::new(path), &roots),
                "expected allowed: {path}"
            );
        }
        for path in [
            "/etc/passwd",
            "/data/cache/../secrets.json",
            "/data/cache-evil/ava.png",
            "/data/cache",
            "relative/cache/ava.png",
            "/home/user/Pictures/photo.jpg",
        ] {
            assert!(
                !local_media_path_within(std::path::Path::new(path), &roots),
                "expected denied: {path}"
            );
        }
    }

    #[test]
    fn allowed_local_media_path_denies_arbitrary_absolute_paths() {
        assert_eq!(allowed_local_media_path("local:///etc/passwd"), None);
        assert_eq!(allowed_local_media_path("/etc/passwd"), None);
        assert_eq!(allowed_local_media_path("https://example.com/a.png"), None);
    }

    #[test]
    fn image_fetch_caps_match_preview_and_hd_bounds() {
        assert_eq!(image_fetch_byte_cap("thumb_abc"), crate::media_resources::PREVIEW_LIMIT);
        assert_eq!(image_fetch_byte_cap("stk_1_2"), crate::media_resources::PREVIEW_LIMIT);
        assert_eq!(image_fetch_byte_cap("avt_abc"), crate::media_resources::PREVIEW_LIMIT);
        assert_eq!(image_fetch_byte_cap("hd_abc"), MAX_TRANSCODE_PNG_BYTES);
    }

    #[test]
    fn copy_image_cap_matches_hd_fetch_bound() {
        assert_eq!(COPY_IMAGE_MAX_BYTES, image_fetch_byte_cap("hd_abc"));
        assert_eq!(COPY_IMAGE_MAX_BYTES, MAX_TRANSCODE_PNG_BYTES);
    }

    #[tokio::test]
    async fn print_source_rejects_unsafe_sender_targets_without_fetching() {
        let client = reqwest::Client::new();
        let scope = std::sync::Arc::new(BackupMediaScope {
            account_id: "acct-a".to_string(),
            generation: 1,
            retired: Default::default(),
        });
        for target in [
            "http://127.0.0.1/secret.png",
            "http://192.168.1.1/photo.png",
            "/etc/passwd",
            "local:///etc/passwd",
        ] {
            let result = load_single_print_source(&client, target, &scope).await;
            assert!(result.is_err(), "expected rejection for {target}");
        }
    }

    #[tokio::test]
    async fn doc_preview_rejects_unsafe_sender_url_without_fetching() {
        let client = reqwest::Client::new();
        for url in [
            "http://127.0.0.1/secret.pdf",
            "http://192.168.1.1/doc.pdf",
            "file:///etc/passwd",
        ] {
            let result = download_preview_bytes(&client, url).await;
            assert!(result.is_err(), "expected rejection for {url}");
        }
    }
}

#[cfg(test)]
mod saved_session_tests {
    use super::*;

    #[test]
    fn expired_saved_session_message_names_the_account() {
        assert_eq!(
            expired_saved_session_message("69213371244506407", "Bang"),
            "Phiên đã lưu của tài khoản Bang đã hết hạn, cần đăng nhập lại bằng QR"
        );
        assert_eq!(
            expired_saved_session_message("69213371244506407", "  "),
            "Phiên đã lưu của tài khoản 69213371244506407 đã hết hạn, cần đăng nhập lại bằng QR"
        );
    }
}

#[cfg(test)]
mod poll_gate_tests {
    use super::PollGate;

    #[test]
    fn idle_request_starts_immediately() {
        let mut gate = PollGate::default();
        assert!(gate.begin());
        assert!(!gate.finish());
    }

    #[test]
    fn mid_poll_requests_coalesce_into_exactly_one_follow_up() {
        let mut gate = PollGate::default();
        assert!(gate.begin());
        assert!(!gate.begin());
        assert!(!gate.begin());
        assert!(gate.finish(), "one follow-up for any number of requests");
        assert!(gate.begin(), "the follow-up runs");
        assert!(!gate.finish(), "no request during the follow-up");
    }

    #[test]
    fn requests_after_finish_start_a_fresh_poll() {
        let mut gate = PollGate::default();
        assert!(gate.begin());
        assert!(!gate.finish());
        assert!(gate.begin());
    }
}
