//! Remote GUI client (ADR 0005, D5/D8/D9): the GUI process keeps the usual
//! `WORKER_TX`/`GuiTx` surface, but `WorkerCmd`s are forwarded to the daemon
//! over IPC instead of a session worker spawned in this process.
//!
//! A manager thread owns the connection lifecycle (connect, `Hello`, writer,
//! ping, reconnect with backoff); a reader thread per connection turns
//! `ServerMsg` frames back into `GuiEvent`s. This module never spawns a
//! daemon and never falls back to an in-process worker (M1).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use eframe::egui;

use crate::account_manager;
use crate::ipc::{self, ClientMsg, Envelope, ServerMsg, WireCmd};

use super::worker::WORKER_TX;
use super::{
    leave_background_mode, request_open_thread, GuiEvent, GuiTx, ThreadFlagKind, WorkerCmd,
    REMOTE_ACCOUNT_GATE_MSG,
};

/// Idle time after which the writer sends `Ping` so a wedged peer is noticed.
const PING_AFTER_IDLE: Duration = Duration::from_secs(20);
/// No complete inbound frame for this long means the peer is wedged: the
/// manager shuts its socket clone down and reconnects (fix wave 2). The
/// reader deliberately has no read timeout: a `SO_RCVTIMEO` expiring
/// mid-frame would desync `read_exact` framing by discarding partial
/// bytes, so liveness is enforced manager-side instead.
const NO_FRAME_TIMEOUT: Duration = Duration::from_secs(45);
/// Bound on every manager write (Hello/Cmd/Ping) so a wedged peer cannot
/// block the manager forever.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// Explicit cap on threads accumulated from one snapshot (fix wave); frames
/// beyond it are dropped instead of growing memory without bound.
const MAX_SNAPSHOT_THREADS: usize = 10_000;
/// Toast for a signed-out snapshot (fix wave): the daemon has no account.
const SIGNED_OUT_MSG: &str = "Tiến trình nền chưa đăng nhập tài khoản nào.";
/// Manager poll slice while connected; disconnect notices land within this.
const POLL_SLICE: Duration = Duration::from_millis(100);

/// Shown once per lost connection (D9).
const DISCONNECTED_MSG: &str = "Mất kết nối với tiến trình nền. Đang thử kết nối lại…";
/// Shown when a command is dropped because no daemon is reachable (D5).
const DROPPED_MSG: &str = "Không gửi được lệnh: chưa kết nối với tiến trình nền.";
/// Shown when a command is dropped because the connected daemon does not
/// support it in remote mode (connected-but-unmapped, distinct from the
/// disconnected drop above).
const UNSUPPORTED_MSG: &str = "Không hỗ trợ lệnh này trong chế độ tiến trình nền.";
/// Shown when a command is dropped because its serialized frame exceeds
/// the IPC frame cap; the connection stays up.
const OVERSIZE_MSG: &str = "Không gửi được lệnh: nội dung quá lớn.";

/// Whether the manager currently holds a live connection it can forward
/// commands on. Maintained by `manager_loop` only: set once a connection's
/// reader is spawned (Hello written), cleared on disconnect, during
/// backoff drains, and in the terminal unsupported-protocol stop. A
/// best-effort snapshot for UI-side preservation decisions (e.g. keeping
/// composer text a drop would otherwise lose) — not a delivery guarantee:
/// a connection can still die between this read and the forward.
static CONNECTED: AtomicBool = AtomicBool::new(false);

/// Per-connection token, bumped when a connection starts and when it ends.
/// A reader still unwinding after a liveness shutdown may hold one buffered
/// frame; the token makes it drop that frame instead of injecting it into the
/// next connection's GUI state.
static CONNECTION_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Queue endpoint for `SyncDaemonPrefs` frames, installed by [`install`].
///
/// Prefs bypass the `WorkerCmd` pump: there is no worker command for them
/// (the daemon bridge consumes the wire form), and the manager coalesces
/// queued syncs so only the newest reaches the daemon.
static PREFS_TX: Mutex<Option<Sender<WireCmd>>> = Mutex::new(None);

/// Set once the connected daemon refused a newer wire command as unknown
/// (a legacy daemon without `SyncDaemonPrefs`/`SetProxy` support). While set,
/// prefs are remembered but not sent and proxy applies are dropped with the
/// usual toast, instead of provoking a refusal per change. Cleared on the
/// next `HelloAck`.
static PREFS_UNSUPPORTED: AtomicBool = AtomicBool::new(false);

/// Queue a `SyncDaemonPrefs` wire command for the manager thread.
///
/// Called by the GUI (remote mode) on every prefs change and once after
/// startup; silently ignored before [`install`] (standalone mode applies
/// prefs locally instead and never calls this).
pub(crate) fn queue_daemon_prefs(wire: WireCmd) {
    let tx = PREFS_TX
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    if let Some(tx) = tx {
        let _ = tx.send(wire);
    }
}

/// Whether a daemon connection is currently live (see `CONNECTED`).
pub fn is_connected() -> bool {
    CONNECTED.load(Ordering::Acquire)
}

/// Why a connection's reader ended.
enum Disc {
    /// EOF or transport error: reconnect with backoff.
    Lost,
    /// Another GUI claimed the daemon first: back off and retry the attach
    /// (with `want_show: false`, so the winner is not popped on retries).
    Busy,
    /// The daemon rejected our protocol version: stop retrying for the
    /// life of this process instead of hammering reconnects.
    UnsupportedProtocol,
}

/// Liveness/backoff signal from the reader for one connection.
enum Activity {
    /// A complete frame arrived (any kind): refreshes the manager's
    /// no-frame deadline only.
    Frame,
    /// The attach snapshot completed (`SnapshotEnd`, or the first event
    /// after it): the daemon proved itself live, so the reconnect
    /// backoff ladder resets.
    Ready,
}

/// GUI-side effects of one connection, gated on its generation: a reader
/// that outlives shutdown must not inject a buffered frame into the next
/// connection's state.
struct ReaderGui {
    generation: u64,
    gui_tx: GuiTx,
}

impl ReaderGui {
    fn live(&self) -> bool {
        CONNECTION_GENERATION.load(Ordering::SeqCst) == self.generation
    }

    fn send(&self, event: GuiEvent) {
        if self.live() {
            let _ = self.gui_tx.send(event);
        }
    }
}

/// Commands dropped silently everywhere (D5 silent list, extended in the
/// fix wave): ambient commands fired automatically, per-render, or as
/// speculative prefetches whose completion/failure is already surfaced (or
/// legitimately invisible) elsewhere, so a drop must never toast. Discrete
/// user actions (sends, edits, deletes, calls, login, backup, print) are
/// deliberately NOT silent: the user is waiting on their outcome.
///
/// Enumerated additions (fix wave): the required `SendTyping`,
/// `ParseLinkPreview`, plus every
/// other ambient variant found by grepping the `WorkerCmd` enum:
/// `ReadNotificationAuthorization`,
/// `CheckForUpdates { silent: true }`, and (fix wave r2)
/// `CheckFriendStatus` (auto-sent once
/// per thread header render). `SuggestComposerStickers`,
/// `FetchVideoThumbnail`, `RefreshBoardPins` and `FetchGroupMembers` were
/// listed here before the IPC-completeness wave: each pins a loading key or
/// set entry whose only clear is its terminal event, so they now synthesize
/// that event instead (see [`ambient_fetch_failure_event`]). `SearchMessages` is ambient
/// too: it is dispatched automatically (debounced) while the user types, and
/// the sidebar's in-RAM matches still answer when the daemon is unreachable.
/// `FetchZInstantCard`, `FetchStickerStore` and `FetchStickerPack` were
/// listed here before the HIGH-3 fix, but each pins a pending flag or key
/// whose only clear is its terminal event, so they now synthesize that
/// event instead of being silent (see [`pending_fetch_failure_event`]).
///
/// Flag-carrying ambient commands are decided by their own flag rather than
/// listed wholesale: `LoadGroupHistory { user_initiated: false }` is the
/// background auto-hydration fired when a thread opens (the variant documents
/// `false` as exactly that), while an explicit "Tải thêm"/"Đồng bộ" click
/// carries `user_initiated: true` and stays loud. `SendSeen` (automatic read
/// receipt on thread open, invisible by design) and `LoadLocalHistory`
/// (automatic deep hydration on thread open) are ambient too: toasting on
/// every thread open while detached would be noise, and the disconnect toast
/// already explains the state. `LoadThreadMediaPage` is silent only for that
/// disconnected drain: it is wire-mapped, so a connected client forwards it,
/// and the connected-unmapped drop site forces it loud (see
/// `drop_cmd_msg_connected`). `SearchThreadMessages` (in-chat search fired
/// per search round), `LoadDraft` (ambient per thread open) and
/// `FlushDrafts` (exit-only drain ack, never forwarded) are silent likewise.
/// Poll commands are deliberately not silent: each sets a busy flag whose
/// only clear is its terminal event, so a dropped poll command synthesizes
/// that failure event instead (see [`poll_failure_event`]).
/// Image fetch commands (`FetchStickerImage`, `FetchBackupImage`,
/// `FetchMapPreview`) and the legacy drawer page (`LoadMediaPage`) are
/// likewise not silent: each pins a loading or request key whose only
/// clear is its terminal event, so a drop synthesizes that failure event
/// instead (see [`fetch_failure_event`]).
/// Remote chat actions (`React`, `DeleteForMe`, `RecallMessage`,
/// `SendSticker`, `SearchStickers`, `PinMessage`, `DownloadFile`) are
/// likewise not silent: each is a discrete user action whose terminal
/// event (or failure status) is the only acknowledgement the viewer
/// gets, so a drop synthesizes that failure event instead (see
/// [`remote_action_failure_event`]). `SearchStickers` in particular
/// pins `sticker_search_loading`, whose only clear is its results
/// event.
/// The pending-state fetches (`TranslateMessage`, `LookupPhone`,
/// `FetchStickerStore`, `FetchStickerPack`, `FetchZInstantCard`) follow the
/// same precedent: each pins a flag or key whose only clear is its terminal
/// event, so a drop synthesizes that event instead of vanishing silently
/// (see [`pending_fetch_failure_event`]). `SearchGifs`/`FetchGifTrending`
/// are included there too: they set busy spinners cleared only by their
/// loaded events.
fn is_silent(cmd: &WorkerCmd) -> bool {
    if let WorkerCmd::CheckForUpdates { silent } = cmd {
        return *silent;
    }
    if let WorkerCmd::LoadGroupHistory { user_initiated, .. } = cmd {
        return !*user_initiated;
    }
    matches!(
        cmd,
        WorkerCmd::PollMessages { .. }
            | WorkerCmd::PersistThreads { .. }
            | WorkerCmd::SaveDraft { .. }
            | WorkerCmd::SendTyping { .. }
            | WorkerCmd::ParseLinkPreview { .. }
            | WorkerCmd::SearchMessages { .. }
            | WorkerCmd::ReadNotificationAuthorization { .. }
            | WorkerCmd::CheckFriendStatus { .. }
            | WorkerCmd::SendSeen { .. }
            | WorkerCmd::LoadLocalHistory(..)
            | WorkerCmd::LoadThreadMediaPage { .. }
            | WorkerCmd::SearchThreadMessages { .. }
            | WorkerCmd::LoadDraft { .. }
            | WorkerCmd::FlushDrafts { .. }
    )
}

/// Drop a command that cannot reach the daemon. Pin/hide/unread were applied
/// optimistically before the command reached this path, so they are rolled
/// back (the rollback itself toasts) instead of only reporting the drop.
fn drop_cmd_msg(gui_tx: &GuiTx, cmd: &WorkerCmd, msg: &str) {
    drop_cmd_msg_inner(gui_tx, cmd, msg, false);
}

/// Drop a command the connected daemon does not support.
///
/// `LoadThreadMediaPage` is wire-mapped today, so a connected client
/// forwards it; the silent classification must never swallow it at this
/// site if that mapping regresses, because a silent drop strands the
/// gallery page with no answer event.
fn drop_cmd_msg_connected(gui_tx: &GuiTx, cmd: &WorkerCmd, msg: &str) {
    drop_cmd_msg_inner(gui_tx, cmd, msg, true);
}

/// Terminal failure event synthesized for a poll command that cannot reach
/// the daemon, mirroring the `CopyImageToClipboard` precedent above.
///
/// Every poll command sets a busy flag (`loading`, `voting`, `lifecycle_busy`
/// or the create draft's `sending`) before it is sent, and each flag is
/// cleared only by its terminal `GuiEvent`, so a drop must answer with that
/// event or the card wedges forever. `PollCreated`'s failure arm clears
/// `draft.sending`; the other arms clear their poll-state flag.
fn poll_failure_event(cmd: &WorkerCmd, msg: &str) -> Option<GuiEvent> {
    let err = || msg.to_string();
    match cmd {
        WorkerCmd::FetchPoll { poll_id } => Some(GuiEvent::PollDetailLoaded {
            poll_id: poll_id.clone(),
            result: Err(err()),
        }),
        WorkerCmd::VotePoll { poll_id, .. } => Some(GuiEvent::PollVoted {
            poll_id: poll_id.clone(),
            result: Err(err()),
        }),
        WorkerCmd::CreatePoll { thread_id, .. } => Some(GuiEvent::PollCreated {
            thread_id: thread_id.clone(),
            result: Err(err()),
        }),
        WorkerCmd::SharePoll { poll_id } => Some(GuiEvent::PollShared {
            poll_id: poll_id.clone(),
            result: Err(err()),
        }),
        WorkerCmd::LockPoll { poll_id } => Some(GuiEvent::PollLocked {
            poll_id: poll_id.clone(),
            result: Err(err()),
        }),
        WorkerCmd::AddPollOption { poll_id, .. } => Some(GuiEvent::PollOptionAdded {
            poll_id: poll_id.clone(),
            result: Err(err()),
        }),
        _ => None,
    }
}

/// Terminal failure event synthesized for a core-flow command that cannot
/// reach the daemon, mirroring the poll precedent above.
///
/// Each command's GUI state clears only on its terminal event: `RequestQr`
/// leaves the login pane on its Loading spinner until `QrReady`/`QrFailed`,
/// `LoginPassword` holds `login_in_progress` until `LoginSuccess`/
/// `LoginFailed`, `EditMessageCommit` has already cleared the composer
/// input before sending, and `SaveMedia` wedges its `saving_media` key
/// until `MediaSaved`. The synthesized `SendFailed` carries no client id,
/// so its handler restores the edited text into the (now empty) composer
/// instead of pushing a failed bubble — the old message was never recalled,
/// so nothing is lost silently.
fn core_failure_event(cmd: &WorkerCmd, msg: &str) -> Option<GuiEvent> {
    match cmd {
        WorkerCmd::RequestQr => Some(GuiEvent::QrFailed(msg.to_string())),
        WorkerCmd::LoginPassword { .. } => Some(GuiEvent::LoginFailed(msg.to_string())),
        WorkerCmd::EditMessageCommit {
            to_id, new_text, ..
        } => Some(GuiEvent::SendFailed {
            thread_id: to_id.clone(),
            text: new_text.clone(),
            error: msg.to_string(),
            client_message_id: None,
        }),
        WorkerCmd::SaveMedia { url, .. } => Some(GuiEvent::MediaSaved {
            url: url.clone(),
            result: Err(msg.to_string()),
        }),
        WorkerCmd::SetMessageStarred {
            uin,
            epoch,
            thread_id,
            msg_id,
            starred,
        } => Some(GuiEvent::MessageStarred {
            uin: uin.clone(),
            epoch: *epoch,
            thread_id: thread_id.clone(),
            msg_id: msg_id.clone(),
            starred: *starred,
            error: Some(msg.to_string()),
        }),
        WorkerCmd::SwitchAccount { .. } => Some(GuiEvent::AccountSwitchFailed(msg.to_string())),
        _ => None,
    }
}
/// Terminal failure event synthesized for an image fetch or legacy drawer
/// page command that cannot reach the daemon.
///
/// Each command pins a key before it is sent (`loading_stickers`,
/// `loading_maps`, or `media_page_requests`) whose only clear is its
/// terminal event, so a drop must answer with that event or the key
/// wedges for the whole session. Sticker and backup failures stay
/// transient (retryable after the existing cooldown, like a worker-side
/// transient failure); the map and page arms carry the drop message.
fn fetch_failure_event(cmd: &WorkerCmd, msg: &str) -> Option<GuiEvent> {
    match cmd {
        WorkerCmd::FetchStickerImage { key, .. } => Some(GuiEvent::StickerImageFailed {
            key: key.clone(),
            permanent: false,
        }),
        WorkerCmd::FetchBackupImage { scope, key, .. } => {
            Some(GuiEvent::BackupImageFetched {
                scope: scope.clone(),
                key: key.clone(),
                result: Err(super::BackupImageError::Transient),
            })
        }
        WorkerCmd::FetchMapPreview { key, .. } => Some(GuiEvent::MapImageFailed {
            key: key.clone(),
            error: msg.to_string(),
        }),
        WorkerCmd::LoadMediaPage { request_id, .. } => Some(GuiEvent::MediaPageLoaded {
            request_id: *request_id,
            rows: Vec::new(),
            has_more: false,
            error: Some(msg.to_string()),
        }),
        _ => None,
    }
}

/// Terminal failure event synthesized for a remote chat action that
/// cannot reach the daemon, mirroring the poll precedent above.
///
/// Each arm replays the exact failure shape its worker handler sends:
/// `React`/`DeleteForMe`/`RecallMessage` answer failures with a
/// `StatusUpdate` (the recall handler strips its prefix and reformats
/// it), `SendSticker` answers `SendFailed` with an empty text (which
/// marks the optimistic sticker bubble Failed by empty-text match),
/// `SearchStickers` answers with empty results (clearing
/// `sticker_search_loading`), `PinMessage` answers with an error
/// `MessagePinResult` (rolling back an optimistic flip, or toasting
/// when remote mode waited for the acknowledgement), and
/// `DownloadFile` answers `FileDownloaded(Err)`.
///
/// Thread-state actions answer with the same terminal event the worker
/// sends on failure, so optimistic state (op_seq baselines, pickers, pending
/// removals) never wedges on a disconnect: `MuteThread` toasts like its
/// handler, `SetSplitPriorityInbox`/`UpdateArchivedThread` answer their
/// completion events with an error (rolling the optimistic toggle back),
/// `SetThreadVanish` toasts because its ack carries no failure shape,
/// `DeleteThread` answers `ThreadDeleted` with an error (the viewer keeps
/// the thread), and `LeaveGroup` answers a failed `GroupLeft`.
fn remote_action_failure_event(cmd: &WorkerCmd, msg: &str) -> Option<GuiEvent> {
    match cmd {
        WorkerCmd::React { .. } => Some(GuiEvent::StatusUpdate(format!(
            "Thả cảm xúc thất bại: {msg}"
        ))),
        WorkerCmd::DeleteForMe { .. } => Some(GuiEvent::StatusUpdate(format!(
            "Xóa tin nhắn thất bại: {msg}"
        ))),
        WorkerCmd::RecallMessage { .. } => Some(GuiEvent::StatusUpdate(format!(
            "Thu hồi thất bại trên máy chủ: {msg}"
        ))),
        WorkerCmd::SendSticker { to_id, .. } => Some(GuiEvent::SendFailed {
            thread_id: to_id.clone(),
            text: String::new(),
            error: msg.to_string(),
            client_message_id: None,
        }),
        WorkerCmd::SearchStickers { keyword } => {
            Some(GuiEvent::StickerSearchResults {
                keyword: keyword.clone(),
                items: Vec::new(),
            })
        }
        WorkerCmd::PinMessage {
            thread_id,
            msg: chat_msg,
            pin,
            ..
        } => Some(GuiEvent::MessagePinResult {
            thread_id: thread_id.clone(),
            msg_id: chat_msg.id.clone(),
            pin: *pin,
            topic_id: String::new(),
            error: Some(msg.to_string()),
        }),
        WorkerCmd::DownloadFile { .. } => {
            Some(GuiEvent::FileDownloaded(Err(msg.to_string())))
        }
        WorkerCmd::MuteThread { .. } => Some(GuiEvent::StatusUpdate(format!(
            "Cập nhật thông báo thất bại: {msg}"
        ))),
        WorkerCmd::SetSplitPriorityInbox {
            uin,
            activation_gen,
            enabled,
            previous,
            op_seq,
        } => Some(GuiEvent::ArchivedChatStatusUpdated {
            uin: uin.clone(),
            activation_gen: *activation_gen,
            enabled: *enabled,
            previous: *previous,
            op_seq: *op_seq,
            error: Some(msg.to_string()),
        }),
        WorkerCmd::UpdateArchivedThread {
            uin,
            activation_gen,
            thread_id,
            is_group,
            archive,
            previous_archived,
            op_seq,
            version,
        } => Some(GuiEvent::ArchivedThreadUpdated {
            uin: uin.clone(),
            activation_gen: *activation_gen,
            thread_id: thread_id.clone(),
            is_group: *is_group,
            archived: *archive,
            previous_archived: *previous_archived,
            op_seq: *op_seq,
            version: *version,
            synced_snapshot: None,
            error: Some(msg.to_string()),
        }),
        WorkerCmd::SetThreadVanish { .. } => Some(GuiEvent::Toast(format!(
            "Không đổi được tin nhắn tự xoá: {msg}"
        ))),
        WorkerCmd::DeleteThread {
            thread_id,
            is_group,
            ..
        } => Some(GuiEvent::ThreadDeleted {
            thread_id: thread_id.clone(),
            is_group: *is_group,
            error: Some(msg.to_string()),
        }),
        WorkerCmd::LeaveGroup {
            uin,
            activation_gen,
            group_id,
            ..
        } => Some(GuiEvent::GroupLeft {
            uin: uin.clone(),
            activation_gen: *activation_gen,
            group_id: group_id.clone(),
            success: false,
            error: Some(msg.to_string()),
        }),
        _ => None,
    }
}

/// Terminal failure event synthesized for a pending-state fetch that
/// cannot reach the daemon, mirroring the poll precedent above.
///
/// Each command pins a flag or key whose only clear is its terminal
/// event, so a drop must answer with that event or the UI wedges for
/// the whole session (HIGH-3): `TranslateMessage` inserts
/// `translate_pending` (cleared only by `MessageTranslated`), `LookupPhone`
/// sets `phone_lookup_loading` (cleared only by `PhoneLookupSuccess`/
/// `PhoneLookupFailed`), `FetchStickerStore` sets `sticker_store_loading`
/// (cleared only by `StickerStoreLoaded`, whose empty arm is the worker's
/// own failure shape), `FetchStickerPack` pins `loading_sticker_packs`
/// (cleared by `StickerPackItemsLoaded`, whose empty arm lands the pack
/// in the failed set so its retry button appears), and `FetchZInstantCard`
/// pins a `zinst_<msg_id>` key in `loading_stickers` (cleared by
/// `StickerImageFailed`, the worker's own failure event). `SearchGifs` and
/// `FetchGifTrending` pin `gif_search_loading`/`gif_trending_loading`,
/// cleared only by their loaded events, so a drop answers with the empty
/// loaded event.
fn pending_fetch_failure_event(cmd: &WorkerCmd, msg: &str) -> Option<GuiEvent> {
    match cmd {
        WorkerCmd::TranslateMessage {
            thread_id,
            msg_id,
            generation,
            ..
        } => Some(GuiEvent::MessageTranslated {
            thread_id: thread_id.clone(),
            msg_id: msg_id.clone(),
            result: Err(msg.to_string()),
            generation: *generation,
        }),
        WorkerCmd::LookupPhone { .. } => {
            Some(GuiEvent::PhoneLookupFailed(msg.to_string()))
        }
        WorkerCmd::FetchStickerStore => Some(GuiEvent::StickerStoreLoaded(Vec::new())),
        WorkerCmd::FetchStickerPack { cate_id, name } => {
            Some(GuiEvent::StickerPackItemsLoaded {
                cate_id: *cate_id,
                name: name.clone(),
                items: Vec::new(),
            })
        }
        WorkerCmd::FetchZInstantCard { msg_id, .. } => {
            Some(GuiEvent::StickerImageFailed {
                key: format!("zinst_{msg_id}"),
                permanent: false,
            })
        }
        WorkerCmd::SearchGifs { keyword, offset } => Some(GuiEvent::GifSearchResults {
            keyword: keyword.clone(),
            offset: *offset,
            items: Vec::new(),
        }),
        WorkerCmd::FetchGifTrending { offset } => Some(GuiEvent::GifTrendingLoaded {
            offset: *offset,
            items: Vec::new(),
        }),
        _ => None,
    }
}

/// Terminal failure event synthesized for a social-feed fetch that cannot
/// reach the daemon, mirroring the poll precedent above.
///
/// Each feed command pins a loading flag before it is sent
/// (`feed_loading_profile`, `feed_loading_avatars`, `feed_loading_timeline`)
/// whose only clear is its terminal event, so a drop must answer with that
/// event or the feed spinner wedges for the whole session. The error arms
/// keep the viewer's error text visible instead of silently emptying it.
fn feed_failure_event(cmd: &WorkerCmd, msg: &str) -> Option<GuiEvent> {
    match cmd {
        WorkerCmd::FetchSocialProfile { .. } => {
            Some(GuiEvent::SocialProfileLoaded(Err(msg.to_string())))
        }
        WorkerCmd::FetchMySocialAvatars { .. } => {
            Some(GuiEvent::SocialAvatarsLoaded(Err(msg.to_string())))
        }
        WorkerCmd::FetchTimelineFeed { .. } => {
            Some(GuiEvent::SocialTimelineLoaded(Err(msg.to_string())))
        }
        _ => None,
    }
}

/// Carried client id preserved on a synthesized `SendFailed`, if any.
///
/// An empty carried id stays `None`: the GUI handler then matches the
/// Pending bubble by thread and text alone (the `EditMessageCommit`
/// precedent in [`core_failure_event`]), while a present id is preserved
/// verbatim so a retry reclaims the same bubble and outbox row.
fn preserved_cli(client_message_id: &str) -> Option<String> {
    (!client_message_id.trim().is_empty()).then(|| client_message_id.to_string())
}

/// Terminal failure event synthesized for a cli-carrying send that cannot
/// reach the daemon, mirroring the poll precedent above.
///
/// [`WorkerCmd::SendMessage`] and [`WorkerCmd::SendQuote`] pin an optimistic
/// Pending bubble keyed by their text and carried client id; the worker
/// answers their failures with `SendFailed` carrying that text and the
/// resolved client id, which marks the bubble Failed and retryable.
/// [`WorkerCmd::SendGif`] answers `SendFailed` with an empty text, matching
/// its bubble, which carries no text. Without this arm a dropped send only
/// toasted and its bubble stayed Pending for the whole session: retrying a
/// Pending bubble only reports that it is still sending.
///
/// Synthesis is deliberately chosen over requeue-and-retry on a reconnect
/// for every drop lane, the manager write-failure lane included: the frame
/// write is not atomic (length prefix and payload are separate writes), so
/// a failed write may have flushed a partial or even a complete frame whose
/// outcome is unknowable here, and replaying a popped command could
/// duplicate a non-idempotent send. The synthesized failure instead leaves
/// the retry to the user, whose retry reuses the preserved client id.
///
/// An attachment batch has no optimistic bubble and its cli id is minted
/// daemon-side, so its failure is reported without one: the caption (if
/// any) comes back to the composer through the GUI handler.
fn send_failure_event(cmd: &WorkerCmd, msg: &str) -> Option<GuiEvent> {
    match cmd {
        WorkerCmd::SendMessage {
            to_id,
            text,
            client_message_id,
            ..
        }
        | WorkerCmd::SendQuote {
            to_id,
            text,
            client_message_id,
            ..
        } => Some(GuiEvent::SendFailed {
            thread_id: to_id.clone(),
            text: text.clone(),
            error: msg.to_string(),
            client_message_id: preserved_cli(client_message_id),
        }),
        WorkerCmd::SendGif {
            to_id,
            client_message_id,
            ..
        } => Some(GuiEvent::SendFailed {
            thread_id: to_id.clone(),
            text: String::new(),
            error: msg.to_string(),
            client_message_id: preserved_cli(client_message_id),
        }),
        WorkerCmd::SendAttachments { to_id, caption, .. } => Some(GuiEvent::SendFailed {
            thread_id: to_id.clone(),
            text: caption.clone(),
            error: msg.to_string(),
            client_message_id: None,
        }),
        WorkerCmd::SendContactCard {
            to_id,
            contact_uid,
            ..
        } => Some(GuiEvent::SendFailed {
            thread_id: to_id.clone(),
            text: String::new(),
            error: msg.to_string(),
            client_message_id: crate::chat::take_send_client_id(
                to_id,
                &crate::chat::send_reservation_key_contact(contact_uid),
            )
            .map(|id| id.to_string()),
        }),
        _ => None,
    }
}

/// Terminal event synthesized for a Desktop/own-format backup command that
/// cannot reach the daemon.
///
/// Every backup command stores its `Arc<BackupOperation>` in the modal and
/// clears it only on its terminal event, so a drop must answer with that
/// event or the modal spins for the whole session. `ExportOwnBackup` is
/// answered by its caller with `BackupFileSelected` plus a toast, the same
/// pair its success path uses.
fn backup_failure_event(cmd: &WorkerCmd, msg: &str) -> Option<GuiEvent> {
    match cmd {
        WorkerCmd::PickDesktopBackup { operation }
        | WorkerCmd::PickOwnBackupDest { operation }
        | WorkerCmd::PickOwnBackupSource { operation } => Some(GuiEvent::BackupFileSelected {
            operation: operation.clone(),
            path: None,
        }),
        WorkerCmd::RecoverDesktopBackupKey { operation, .. } => {
            Some(GuiEvent::BackupKeyRecovered {
                operation: operation.clone(),
                result: Err(msg.to_string()),
            })
        }
        WorkerCmd::ImportDesktopBackup { operation, .. } => {
            Some(GuiEvent::BackupImportFinished {
                operation: operation.clone(),
                result: Err(msg.to_string()),
            })
        }
        WorkerCmd::ImportOwnBackup { operation, .. } => Some(GuiEvent::OwnBackupImported {
            operation: operation.clone(),
            result: Err(msg.to_string()),
        }),
        _ => None,
    }
}

/// Terminal event synthesized for a print / photo-editor command that cannot
/// reach the daemon.
///
/// Each request id pins a modal flag (`loading`, `printing`, `exporting`, or
/// `photo_editor_loading`) whose only clear is its terminal event, so a drop
/// must answer with that event or the modal spins forever.
fn print_failure_event(cmd: &WorkerCmd, msg: &str) -> Option<GuiEvent> {
    match cmd {
        WorkerCmd::LoadPrintPreview { request_id, .. } => Some(GuiEvent::PrintImageFailed {
            request_id: *request_id,
            printers: Vec::new(),
            error: msg.to_string(),
        }),
        WorkerCmd::LoadPhotoEditorSource { request_id, .. } => {
            Some(GuiEvent::PhotoEditorSourceFailed {
                request_id: *request_id,
                error: msg.to_string(),
            })
        }
        WorkerCmd::ExecuteImagePrint { request_id, .. } => Some(GuiEvent::ImagePrintFinished {
            request_id: *request_id,
            result: Err(msg.to_string()),
        }),
        WorkerCmd::ExportPrintPagePng { request_id, .. } => Some(GuiEvent::PrintPageExported {
            request_id: *request_id,
            result: Err(msg.to_string()),
        }),
        _ => None,
    }
}

/// Terminal event synthesized for an update command that cannot reach the
/// daemon: `update_checking` and `update_downloading` clear only on these.
fn update_failure_event(cmd: &WorkerCmd, msg: &str) -> Option<GuiEvent> {
    match cmd {
        WorkerCmd::CheckForUpdates { silent } => Some(GuiEvent::UpdateCheckFinished {
            result: Err(msg.to_string()),
            silent: *silent,
        }),
        WorkerCmd::DownloadAndApplyUpdate { .. } => Some(GuiEvent::UpdateDownloadStatus {
            downloading: false,
            message: format!("Lỗi cập nhật: {msg}"),
        }),
        _ => None,
    }
}

/// Terminal event synthesized for an ambient fetch whose loading key or set
/// entry clears only on its answer event.
fn ambient_fetch_failure_event(cmd: &WorkerCmd, msg: &str) -> Option<GuiEvent> {
    match cmd {
        WorkerCmd::RefreshBoardPins { thread_id, .. } => Some(GuiEvent::BoardPinsUpdated {
            thread_id: thread_id.clone(),
            topics: Vec::new(),
            error: Some(msg.to_string()),
        }),
        WorkerCmd::FetchGroupMembers { group_id } => Some(GuiEvent::GroupMembersLoaded {
            group_id: group_id.clone(),
            members: Vec::new(),
        }),
        WorkerCmd::SuggestComposerStickers { keyword } => {
            Some(GuiEvent::ComposerStickerSuggestions {
                keyword: keyword.clone(),
                items: Vec::new(),
            })
        }
        WorkerCmd::FetchVideoThumbnail { key, .. } => Some(GuiEvent::StickerImageFailed {
            key: key.clone(),
            permanent: false,
        }),
        _ => None,
    }
}

/// Remove a dropped voice recording exactly as the worker handler does
/// after a send settles: the file first, then its owner-only directory.
fn cleanup_dropped_voice(
    voice_path: &std::path::Path,
    voice_dir: Option<&std::path::Path>,
) {
    let _ = std::fs::remove_file(voice_path);
    if let Some(dir) = voice_dir {
        let _ = std::fs::remove_dir(dir);
    }
}

fn drop_cmd_msg_inner(gui_tx: &GuiTx, cmd: &WorkerCmd, msg: &str, connected_unmapped: bool) {
    let flag = match cmd {
        WorkerCmd::PinThread {
            thread_id,
            pin,
            op_seq,
            ..
        } => Some((ThreadFlagKind::Pin, thread_id, *pin, *op_seq)),
        WorkerCmd::MarkThreadUnread {
            thread_id,
            unread,
            op_seq,
            ..
        } => Some((ThreadFlagKind::MarkUnread, thread_id, *unread, *op_seq)),
        WorkerCmd::HideThread {
            thread_id,
            hide,
            op_seq,
            ..
        } => Some((ThreadFlagKind::Hide, thread_id, *hide, *op_seq)),
        _ => None,
    };
    if let Some((kind, thread_id, desired, op_seq)) = flag {
        if op_seq != 0 {
            let _ = gui_tx.send(GuiEvent::ThreadFlagDropped {
                kind,
                thread_id: thread_id.clone(),
                desired,
                op_seq,
                message: msg.to_string(),
            });
            return;
        }
    }
    if let WorkerCmd::FetchDocPreview { msg_id, .. } = cmd {
        let _ = gui_tx.send(GuiEvent::DocPreviewFailed {
            msg_id: msg_id.clone(),
            err: msg.to_string(),
        });
        return;
    }
    if let WorkerCmd::CopyImageToClipboard { request_id, .. } = cmd {
        let _ = gui_tx.send(GuiEvent::ImageCopiedToClipboard {
            request_id: *request_id,
            result: Err(super::CopyImageError::Unavailable),
        });
        return;
    }
    if let Some(event) = poll_failure_event(cmd, msg) {
        let _ = gui_tx.send(event);
        return;
    }
    if let Some(event) = core_failure_event(cmd, msg) {
        let _ = gui_tx.send(event);
        return;
    }
    if let Some(event) = fetch_failure_event(cmd, msg) {
        let _ = gui_tx.send(event);
        return;
    }
    if let Some(event) = remote_action_failure_event(cmd, msg) {
        let _ = gui_tx.send(event);
        return;
    }
    if let Some(event) = pending_fetch_failure_event(cmd, msg) {
        let _ = gui_tx.send(event);
        return;
    }
    if let Some(event) = feed_failure_event(cmd, msg) {
        let _ = gui_tx.send(event);
        return;
    }
    if let WorkerCmd::ExportOwnBackup { operation, .. } = cmd {
        let _ = gui_tx.send(GuiEvent::BackupFileSelected {
            operation: operation.clone(),
            path: None,
        });
        let _ = gui_tx.send(GuiEvent::Toast(msg.to_string()));
        return;
    }
    if let Some(event) = backup_failure_event(cmd, msg) {
        let _ = gui_tx.send(event);
        return;
    }
    if let Some(event) = print_failure_event(cmd, msg) {
        let _ = gui_tx.send(event);
        return;
    }
    if let Some(event) = update_failure_event(cmd, msg) {
        let _ = gui_tx.send(event);
        return;
    }
    if let Some(event) = ambient_fetch_failure_event(cmd, msg) {
        let _ = gui_tx.send(event);
        return;
    }
    if let Some(event) = send_failure_event(cmd, msg) {
        let _ = gui_tx.send(event);
        return;
    }
    if let WorkerCmd::SendVoice {
        voice_path,
        voice_dir,
        ..
    } = cmd
    {
        cleanup_dropped_voice(voice_path, voice_dir.as_deref());
        let _ = gui_tx.send(GuiEvent::Toast(msg.to_string()));
        return;
    }
    let force_loud =
        connected_unmapped && matches!(cmd, WorkerCmd::LoadThreadMediaPage { .. });
    if force_loud || !is_silent(cmd) {
        let _ = gui_tx.send(GuiEvent::Toast(msg.to_string()));
    }
}

/// Drop a command that cannot reach the daemon, toasting unless it is silent.
fn drop_cmd(gui_tx: &GuiTx, cmd: &WorkerCmd) {
    drop_cmd_msg(gui_tx, cmd, DROPPED_MSG);
}

/// Adopt an event's `(uin, epoch)` only when it moves the generation forward.
///
/// A cache-rejected stale event is still forwarded, so blind adoption would
/// rewind the epoch. A different account needs a strictly newer epoch (a real
/// switch bumps it); the same account accepts an equal epoch (a no-op).
/// `SnapshotBegin` keeps exact adoption instead: a fresh daemon session may
/// restart its epoch space.
fn adopt_event_account(uin: &str, epoch: u64) {
    let active = account_manager::active_uin();
    let current = account_manager::account_epoch();
    if epoch > current || (epoch == current && active == uin) {
        account_manager::adopt_active_account(uin, epoch);
    }
}

/// Drive the app-lock watchdog from the viewer process.
///
/// The session worker's watchdog runs in the daemon in remote mode and its
/// `SystemWakeDetected`/`LockWatchdogTick` events are not on the wire, so an
/// idle or post-sleep viewer would not repaint and could miss its auto-lock.
/// The GUI already re-checks sleep jump and idle expiry every frame
/// (`gui.rs` update loop); this thread only supplies the periodic repaint
/// that makes those checks run while the window is idle, mirroring the
/// worker's 5 s cadence and its sleep-jump detection.
fn spawn_local_lock_watchdog(gui_tx: GuiTx, ctx: egui::Context) {
    std::thread::spawn(move || {
        let mut last_wall = crate::login::unix_now();
        loop {
            std::thread::sleep(Duration::from_secs(5));
            let now_wall = crate::login::unix_now();
            if let Some(jump_secs) =
                crate::app_lock::classify_sleep_jump(last_wall, now_wall, true)
            {
                let _ = gui_tx.send(GuiEvent::SystemWakeDetected { jump_secs });
                ctx.request_repaint();
            } else if super::worker::idle_lock_timeout_secs() > 0 {
                let _ = gui_tx.send(GuiEvent::LockWatchdogTick);
                ctx.request_repaint();
            }
            last_wall = now_wall;
        }
    });
}

/// Run one notification-authorization query/request off the UI thread and
/// answer with the usual terminal `GuiEvent`.
///
/// The OS permission is an app-level property, and the viewer is the
/// process with a window, so the daemon never needs to answer this.
fn spawn_notification_authorization(request_id: u64, request: bool, gui_tx: GuiTx) {
    std::thread::spawn(move || {
        let result = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt.block_on(async {
                if request {
                    crate::native_notifications::request_if_user_action(true).await
                } else {
                    crate::native_notifications::status().await
                }
            }),
            Err(_) => Err(crate::native_notifications::NotificationError::Io),
        };
        let _ = gui_tx.send(GuiEvent::NotificationAuthorization { request_id, result });
    });
}

/// Install the remote `WORKER_TX` and start the IPC manager thread.
///
/// Called from `ZaloGuiApp::new` instead of `spawn_session_worker` in remote
/// mode. If `WORKER_TX` was already set, logs loudly and does nothing.
pub fn install(gui_tx: GuiTx, ctx: egui::Context) {
    let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel::<WorkerCmd>();
    if WORKER_TX.set(cmd_tx).is_err() {
        crate::logger::log_error(
            "gui::ipc_client::install",
            "WORKER_TX đã được đặt trước đó; bỏ qua cài đặt IPC client",
        );
        return;
    }

    let (pump_tx, pump_rx) = std::sync::mpsc::channel::<WorkerCmd>();
    let pump_gui = gui_tx.clone();
    let pump_ctx = ctx.clone();
    if let Err(err) = std::thread::Builder::new()
        .name("zalo-ipc-pump".into())
        .spawn(move || {
            while let Some(cmd) = cmd_rx.blocking_recv() {
                match &cmd {
                    WorkerCmd::ReadNotificationAuthorization { request_id } => {
                        spawn_notification_authorization(*request_id, false, pump_gui.clone());
                        continue;
                    }
                    WorkerCmd::RequestNotificationAuthorization { request_id } => {
                        spawn_notification_authorization(*request_id, true, pump_gui.clone());
                        continue;
                    }
                    _ => {}
                }
                if matches!(&cmd, WorkerCmd::TriggerScreenshot) {
                    if super::worker::cancel_screenshot_watch() {
                        pump_ctx.request_repaint();
                    } else {
                        let gui = pump_gui.clone();
                        let ctx = pump_ctx.clone();
                        std::thread::spawn(move || {
                            super::worker::capture_screen_interactive(gui, ctx)
                        });
                    }
                    continue;
                }
                if pump_tx.send(cmd).is_err() {
                    break;
                }
            }
        })
    {
        crate::logger::log_error("gui::ipc_client::install", &err.to_string());
        return;
    }

    let (prefs_tx, prefs_rx) = std::sync::mpsc::channel::<WireCmd>();
    *PREFS_TX
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(prefs_tx);

    spawn_local_lock_watchdog(gui_tx.clone(), ctx.clone());

    if let Err(err) = std::thread::Builder::new()
        .name("zalo-ipc-client".into())
        .spawn(move || manager_loop(pump_rx, prefs_rx, gui_tx, ctx))
    {
        crate::logger::log_error("gui::ipc_client::install", &err.to_string());
    }
}

/// Drain commands for `dur`, dropping each (with toast unless silent).
fn drain_for(rx: &Receiver<WorkerCmd>, gui_tx: &GuiTx, dur: Duration) {
    let deadline = ipc::Deadline::after(dur);
    loop {
        let remain = deadline.remaining_saturating();
        if remain.is_zero() {
            return;
        }
        match rx.recv_timeout(remain) {
            Ok(cmd) => drop_cmd(gui_tx, &cmd),
            Err(_) => return,
        }
    }
}

/// Owns the connection lifecycle: connect, `Hello`, forward commands, ping,
/// and reconnect with 0.5s → 1s → 2s → 5s (cap) backoff after a loss.
///
/// A command whose frame fails to write was already popped from the channel,
/// so before tearing the connection down it is answered through the same
/// drop synthesis as a disconnected drain (`drop_cmd`, with the disconnected
/// reason): synthesis consumes it exactly once, and the reconnect replay
/// (`Hello`, then the retained prefs frame) holds no copy of it, so no
/// terminal event can be synthesized twice for one command. Commands still
/// queued in the channel at that point keep the usual disconnected-drain
/// synthesis during the backoff.
fn manager_loop(
    rx: Receiver<WorkerCmd>,
    prefs_rx: Receiver<WireCmd>,
    gui_tx: GuiTx,
    ctx: egui::Context,
) {
    let backoffs = [
        Duration::from_millis(500),
        Duration::from_secs(1),
        Duration::from_secs(2),
        Duration::from_secs(5),
    ];
    let mut backoff_idx = 0usize;
    let mut seq: u64 = 1;
    let mut nonce: u64 = 1;
    let mut stopped = false;
    let mut hello_want_show = true;
    let mut last_prefs: Option<WireCmd> = None;

    'outer: loop {
        CONNECTED.store(false, Ordering::Release);
        let generation = CONNECTION_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
        if stopped {
            while prefs_rx.try_recv().is_ok() {}
            match rx.recv() {
                Ok(cmd) => drop_cmd(&gui_tx, &cmd),
                Err(_) => return,
            }
            continue 'outer;
        }

        let stream = match ipc::connect() {
            Ok(s) => s,
            Err(err) => {
                crate::logger::log_error(
                    "gui::ipc_client",
                    &format!("không kết nối được tới tiến trình nền: {err}"),
                );
                drain_for(&rx, &gui_tx, backoffs[backoff_idx]);
                backoff_idx = (backoff_idx + 1).min(backoffs.len() - 1);
                continue 'outer;
            }
        };
        let mut write_half = match stream.try_clone() {
            Ok(s) => s,
            Err(err) => {
                crate::logger::log_error("gui::ipc_client", &err.to_string());
                let _ = stream.shutdown(std::net::Shutdown::Both);
                drain_for(&rx, &gui_tx, backoffs[backoff_idx]);
                backoff_idx = (backoff_idx + 1).min(backoffs.len() - 1);
                continue 'outer;
            }
        };
        let _ = write_half.set_write_timeout(Some(WRITE_TIMEOUT));

        let hello = Envelope {
            v: ipc::PROTOCOL_V,
            seq,
            body: ClientMsg::Hello {
                protocol: ipc::PROTOCOL_V,
                client_version: env!("CARGO_PKG_VERSION").to_string(),
                wants_snapshot: true,
                want_show: hello_want_show,
                open_thread: None,
            },
        };
        seq += 1;
        if ipc::write_envelope(&mut write_half, &hello).is_err() {
            let _ = write_half.shutdown(std::net::Shutdown::Both);
            drain_for(&rx, &gui_tx, backoffs[backoff_idx]);
            backoff_idx = (backoff_idx + 1).min(backoffs.len() - 1);
            continue 'outer;
        }
        while let Ok(wire) = prefs_rx.try_recv() {
            last_prefs = Some(wire);
        }
        if let Some(wire) = &last_prefs {
            PREFS_UNSUPPORTED.store(false, Ordering::Release);
            let frame = Envelope {
                v: ipc::PROTOCOL_V,
                seq,
                body: ClientMsg::Cmd(wire.clone()),
            };
            seq += 1;
            if ipc::write_envelope(&mut write_half, &frame).is_err() {
                let _ = write_half.shutdown(std::net::Shutdown::Both);
                drain_for(&rx, &gui_tx, backoffs[backoff_idx]);
                backoff_idx = (backoff_idx + 1).min(backoffs.len() - 1);
                continue 'outer;
            }
        }
        // No read timeout on the live connection (see NO_FRAME_TIMEOUT):
        // the reader blocks in `read_exact` and the manager enforces
        // liveness by shutting its clone down.

        let (disc_tx, disc_rx) = std::sync::mpsc::channel::<Disc>();
        let (activity_tx, activity_rx) = std::sync::mpsc::channel::<Activity>();
        let reader_gui = ReaderGui {
            generation,
            gui_tx: gui_tx.clone(),
        };
        let reader_ctx = ctx.clone();
        if let Err(err) = std::thread::Builder::new()
            .name("zalo-ipc-reader".into())
            .spawn(move || {
                reader_loop(stream, reader_gui, reader_ctx, disc_tx, activity_tx)
            })
        {
            crate::logger::log_error("gui::ipc_client", &err.to_string());
            let _ = write_half.shutdown(std::net::Shutdown::Both);
            drain_for(&rx, &gui_tx, backoffs[backoff_idx]);
            backoff_idx = (backoff_idx + 1).min(backoffs.len() - 1);
            continue 'outer;
        }

        let mut timers = ipc::IdleTimers::new();
        CONNECTED.store(true, Ordering::Release);
        // Keys still pinned as loading were requested on a dead connection:
        // their answers can never arrive, so release them for a retry.
        let _ = gui_tx.send(GuiEvent::DaemonReconnected);
        'conn: loop {
            while let Ok(activity) = activity_rx.try_recv() {
                timers.note_frame();
                if matches!(activity, Activity::Ready) {
                    backoff_idx = 0;
                    hello_want_show = true;
                }
            }
            match disc_rx.try_recv() {
                Ok(Disc::Busy) => {
                    hello_want_show = false;
                    let _ = write_half.shutdown(std::net::Shutdown::Both);
                    break 'conn;
                }
                Ok(Disc::UnsupportedProtocol) => {
                    stopped = true;
                    let _ = write_half.shutdown(std::net::Shutdown::Both);
                    break 'conn;
                }
                Ok(Disc::Lost) => {
                    let _ = gui_tx.send(GuiEvent::StatusUpdate(DISCONNECTED_MSG.to_string()));
                    let _ = write_half.shutdown(std::net::Shutdown::Both);
                    break 'conn;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    let _ = gui_tx.send(GuiEvent::StatusUpdate(DISCONNECTED_MSG.to_string()));
                    let _ = write_half.shutdown(std::net::Shutdown::Both);
                    break 'conn;
                }
            }
            // No frame for 45 s: the peer is wedged (the Ping cadence
            // should have kept a healthy one alive). Shutting down our
            // clone wakes the reader; then reconnect with backoff.
            if timers.frame_idle() >= NO_FRAME_TIMEOUT {
                crate::logger::log_error(
                    "gui::ipc_client",
                    "không nhận frame nào quá lâu; ngắt kết nối để kết nối lại",
                );
                let _ = gui_tx.send(GuiEvent::StatusUpdate(DISCONNECTED_MSG.to_string()));
                let _ = write_half.shutdown(std::net::Shutdown::Both);
                break 'conn;
            }
            if timers.frame_idle() >= PING_AFTER_IDLE
                && timers.ping_idle() >= PING_AFTER_IDLE
            {
                timers.note_ping();
                let frame = Envelope {
                    v: ipc::PROTOCOL_V,
                    seq,
                    body: ClientMsg::Ping { nonce },
                };
                nonce += 1;
                seq += 1;
                if ipc::write_envelope(&mut write_half, &frame).is_err() {
                    let _ = gui_tx.send(GuiEvent::StatusUpdate(DISCONNECTED_MSG.to_string()));
                    let _ = write_half.shutdown(std::net::Shutdown::Both);
                    break 'conn;
                }
            }

            let mut newest_prefs: Option<WireCmd> = None;
            while let Ok(wire) = prefs_rx.try_recv() {
                newest_prefs = Some(wire);
            }
            if let Some(wire) = newest_prefs {
                last_prefs = Some(wire.clone());
                if !PREFS_UNSUPPORTED.load(Ordering::Acquire) {
                    let frame = Envelope {
                        v: ipc::PROTOCOL_V,
                        seq,
                        body: ClientMsg::Cmd(wire),
                    };
                    seq += 1;
                    if ipc::write_envelope(&mut write_half, &frame).is_err() {
                        let _ = gui_tx
                            .send(GuiEvent::StatusUpdate(DISCONNECTED_MSG.to_string()));
                        let _ = write_half.shutdown(std::net::Shutdown::Both);
                        break 'conn;
                    }
                }
            }

            match rx.recv_timeout(POLL_SLICE) {
                Ok(cmd) => {
                    // M1 choke point: Logout is never forwarded, the daemon
                    // owns the account.
                    if matches!(cmd, WorkerCmd::Logout) {
                        let _ = gui_tx
                            .send(GuiEvent::StatusUpdate(REMOTE_ACCOUNT_GATE_MSG.to_string()));
                    } else {
                        let write_err = match super::ipc_convert::worker_cmd_to_wire(&cmd) {
                            Some(wire)
                                if PREFS_UNSUPPORTED.load(Ordering::Acquire)
                                    && matches!(wire, WireCmd::SetProxy { .. }) =>
                            {
                                drop_cmd(&gui_tx, &cmd);
                                false
                            }
                            Some(wire) => {
                                let frame = Envelope {
                                    v: ipc::PROTOCOL_V,
                                    seq,
                                    body: ClientMsg::Cmd(wire),
                                };
                                match serde_json::to_vec(&frame) {
                                    Ok(payload)
                                        if payload.len() > ipc::MAX_FRAME_BYTES as usize =>
                                    {
                                        drop_cmd_msg(&gui_tx, &cmd, OVERSIZE_MSG);
                                        false
                                    }
                                    Ok(payload) => {
                                        seq += 1;
                                        ipc::write_frame(&mut write_half, &payload).is_err()
                                    }
                                    Err(_) => true,
                                }
                            }
                            None => {
                                // Unmapped in remote mode: toast, don't send.
                                drop_cmd_msg_connected(&gui_tx, &cmd, UNSUPPORTED_MSG);
                                false
                            }
                        };
                        if write_err {
                            drop_cmd(&gui_tx, &cmd);
                            let _ =
                                gui_tx.send(GuiEvent::StatusUpdate(DISCONNECTED_MSG.to_string()));
                            let _ = write_half.shutdown(std::net::Shutdown::Both);
                            break 'conn;
                        }
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    CONNECTED.store(false, Ordering::Release);
                    let _ = write_half.shutdown(std::net::Shutdown::Both);
                    return;
                }
            }
        }

        CONNECTION_GENERATION.fetch_add(1, Ordering::SeqCst);
        CONNECTED.store(false, Ordering::Release);
        if stopped {
            continue 'outer;
        }
        drain_for(&rx, &gui_tx, backoffs[backoff_idx]);
        backoff_idx = (backoff_idx + 1).min(backoffs.len() - 1);
    }
}

/// Read `ServerMsg` frames for one connection and inject `GuiEvent`s.
///
/// Adopts the account epoch on `SnapshotBegin` and on every epoch-carrying
/// `WireEvent` *before* injecting it (D8), accumulates snapshot threads, and
/// emits exactly one `StartupThreadsLoaded` per snapshot — the variant the
/// in-process worker sends at boot.
fn reader_loop(
    mut stream: ipc::IpcStream,
    gui: ReaderGui,
    ctx: egui::Context,
    disc_tx: Sender<Disc>,
    activity_tx: Sender<Activity>,
) {
    let mut pending_account: Option<ipc::AccountInfo> = None;
    let mut pending_threads: Vec<crate::chat::Thread> = Vec::new();
    let mut in_snapshot = false;
    let mut pending_total_threads: Option<usize> = None;
    let mut pending_received: usize = 0;
    let mut logged_overflow = false;
    let mut pending_last_snapshot_seq: Option<u64> = None;
    let mut snapshot_done = false;
    let mut ready_sent = false;

    loop {
        match ipc::read_envelope::<ServerMsg>(&mut stream) {
            Ok(frame) => {
                let _ = activity_tx.send(Activity::Frame);
                let frame_seq = frame.seq;
                match frame.body {
                    ServerMsg::HelloAck { protocol, .. } => {
                        if protocol != ipc::PROTOCOL_V {
                            crate::logger::log_error(
                                "gui::ipc_client::reader",
                                "HelloAck với phiên bản giao thức không tương thích; dừng kết nối lại",
                            );
                            gui.send(GuiEvent::StatusUpdate(
                                "Phiên bản giao thức IPC không tương thích. Hãy khởi động lại ứng dụng."
                                    .to_string(),
                            ));
                            let _ = disc_tx.send(Disc::UnsupportedProtocol);
                            return;
                        }
                        PREFS_UNSUPPORTED.store(false, Ordering::Release);
                    }
                    ServerMsg::SnapshotBegin {
                        account,
                        total_threads,
                    } => {
                        in_snapshot = true;
                        pending_threads.clear();
                        pending_total_threads = Some(total_threads);
                        pending_received = 0;
                        logged_overflow = false;
                        pending_last_snapshot_seq = Some(frame_seq);
                        if let Some(acc) = &account {
                            if gui.live() && !acc.uin.is_empty() && acc.epoch != 0 {
                                account_manager::adopt_active_account(&acc.uin, acc.epoch);
                            }
                        }
                        pending_account = account;
                    }
                    ServerMsg::SnapshotThread { thread } => {
                        if !in_snapshot {
                            crate::logger::log_error(
                                "gui::ipc_client::reader",
                                "SnapshotThread ngoài snapshot; bỏ qua",
                            );
                        } else {
                            pending_received += 1;
                            pending_last_snapshot_seq = Some(frame_seq);
                            if pending_threads.len() >= MAX_SNAPSHOT_THREADS {
                                if !logged_overflow {
                                    logged_overflow = true;
                                    crate::logger::log_error(
                                        "gui::ipc_client::reader",
                                        "snapshot vượt giới hạn thread; bỏ qua phần còn lại",
                                    );
                                }
                            } else {
                                pending_threads.push(thread);
                            }
                        }
                    }
                    ServerMsg::SnapshotEnd { seq } => {
                        in_snapshot = false;
                        snapshot_done = true;
                        if let Some(total) = pending_total_threads.take() {
                            if pending_received != total {
                                crate::logger::log_error(
                                    "gui::ipc_client::reader",
                                    &format!(
                                        "snapshot lệch số thread: nhận {pending_received}/{total}"
                                    ),
                                );
                            }
                        }
                        if let Some(expected_seq) = pending_last_snapshot_seq.take() {
                            if seq != expected_seq {
                                crate::logger::log_error(
                                    "gui::ipc_client::reader",
                                    &format!(
                                        "SnapshotEnd seq lệch: expected {expected_seq}, got {seq}"
                                    ),
                                );
                            }
                        }
                        if !ready_sent {
                            ready_sent = true;
                            let _ = activity_tx.send(Activity::Ready);
                        }
                        let account_info = pending_account.take();
                        let mut threads = std::mem::take(&mut pending_threads);
                        pending_received = 0;
                        match account_info {
                            Some(acc) => {
                                for t in &mut threads {
                                    t.unread.fresh = true;
                                    t.unread.settings_fresh = true;
                                    for msg in &mut t.messages {
                                        msg.reaction_snapshot_fresh = msg.reaction_snapshot;
                                    }
                                }
                                gui.send(GuiEvent::StartupThreadsLoaded {
                                    account: acc.uin.clone(),
                                    epoch: acc.epoch,
                                    threads,
                                    name: acc.name.clone(),
                                    avatar: acc.avatar.clone(),
                                    send2me_id: acc.send2me_id.clone(),
                                    is_logged_in: acc.is_logged_in,
                                    expired: acc.expired,
                                });
                            }
                            None => {
                                gui.send(GuiEvent::StartupThreadsLoaded {
                                    account: String::new(),
                                    epoch: 0,
                                    threads: Vec::new(),
                                    name: String::new(),
                                    avatar: None,
                                    send2me_id: String::new(),
                                    is_logged_in: false,
                                    expired: false,
                                });
                                gui.send(GuiEvent::StatusUpdate(SIGNED_OUT_MSG.to_string()));
                            }
                        }
                    }
                    ServerMsg::Event(wire) => {
                        if snapshot_done && !ready_sent {
                            ready_sent = true;
                            let _ = activity_tx.send(Activity::Ready);
                        }
                        if let Some((uin, epoch)) = wire.account_epoch() {
                            if gui.live() && !uin.is_empty() {
                                adopt_event_account(&uin, epoch);
                            }
                        }
                        gui.send(wire.into_gui_event());
                    }
                    ServerMsg::ShowWindow => {
                        if gui.live() {
                            leave_background_mode(&ctx);
                        }
                    }
                    ServerMsg::OpenThread {
                        thread_id,
                        reply_focus,
                    } => {
                        if gui.live() {
                            if reply_focus {
                                crate::os_notify::request_banner_reply_focus(
                                    thread_id.clone(),
                                );
                            }
                            request_open_thread(thread_id);
                            leave_background_mode(&ctx);
                        }
                    }
                    ServerMsg::Pong { .. } => {}
                    ServerMsg::Error { code, message } => {
                        if code == ipc::ERR_UNKNOWN_MESSAGE {
                            // Refusal is not a loop: silence further prefs
                            // until the next handshake.
                            if !PREFS_UNSUPPORTED.swap(true, Ordering::AcqRel) {
                                crate::logger::log_error(
                                    "gui::ipc_client::reader",
                                    "tiến trình nền từ chối lệnh không được hỗ trợ; ngừng đồng bộ prefs tới khi kết nối lại",
                                );
                                gui.send(GuiEvent::StatusUpdate(UNSUPPORTED_MSG.to_string()));
                            }
                        } else {
                            gui.send(GuiEvent::StatusUpdate(message));
                        }
                        if code == ipc::ERR_BUSY {
                            let _ = disc_tx.send(Disc::Busy);
                            return;
                        }
                        if code == ipc::ERR_UNSUPPORTED_PROTOCOL {
                            let _ = disc_tx.send(Disc::UnsupportedProtocol);
                            return;
                        }
                    }
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Unsupported => {
                // Version mismatch is terminal: the peer will not switch.
                crate::logger::log_error(
                    "gui::ipc_client::reader",
                    "envelope IPC sai phiên bản giao thức; dừng kết nối lại",
                );
                gui.send(GuiEvent::StatusUpdate(
                    "Phiên bản giao thức IPC không tương thích. Hãy khởi động lại ứng dụng."
                        .to_string(),
                ));
                let _ = disc_tx.send(Disc::UnsupportedProtocol);
                return;
            }
            Err(err) if err.kind() == std::io::ErrorKind::InvalidData => {
                // Decode failure: framing stayed in sync, skip. Not liveness
                // activity: garbage must not keep a wedged peer alive.
                crate::logger::log_error(
                    "gui::ipc_client::reader",
                    "frame IPC lỗi giải mã; bỏ qua frame",
                );
            }
            Err(err) => {
                // Transport errors are fatal for this connection; a clean
                // EOF at a frame boundary is a normal detach. Never log
                // payloads (D12).
                if err.kind() != std::io::ErrorKind::UnexpectedEof {
                    crate::logger::log_error(
                        "gui::ipc_client::reader",
                        &format!("đọc IPC lỗi: {:?}", err.kind()),
                    );
                }
                let _ = disc_tx.send(Disc::Lost);
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every poll command must synthesize the terminal failure event that
    /// clears its busy flag, and no poll command may be silent.
    #[test]
    fn poll_drops_synthesize_failure_events() {
        let draft = crate::poll::PollCreateDraft {
            question: "Ăn gì?".to_string(),
            options: vec!["Phở".to_string()],
            allow_multi_choices: false,
            allow_add_new_option: true,
            is_anonymous: false,
            is_hide_vote_preview: false,
            expired_time: 0,
        };
        let cases: Vec<(WorkerCmd, fn(&GuiEvent) -> bool)> = vec![
            (
                WorkerCmd::FetchPoll {
                    poll_id: "p1".to_string(),
                },
                |ev| {
                    matches!(ev, GuiEvent::PollDetailLoaded { poll_id, result: Err(e) } if poll_id == "p1" && e == "mất kết nối")
                },
            ),
            (
                WorkerCmd::VotePoll {
                    poll_id: "p1".to_string(),
                    option_ids: vec![11],
                },
                |ev| {
                    matches!(ev, GuiEvent::PollVoted { poll_id, result: Err(e) } if poll_id == "p1" && e == "mất kết nối")
                },
            ),
            (
                WorkerCmd::CreatePoll {
                    thread_id: "g1".to_string(),
                    draft,
                },
                |ev| {
                    matches!(ev, GuiEvent::PollCreated { thread_id, result: Err(e) } if thread_id == "g1" && e == "mất kết nối")
                },
            ),
            (
                WorkerCmd::SharePoll {
                    poll_id: "p1".to_string(),
                },
                |ev| {
                    matches!(ev, GuiEvent::PollShared { poll_id, result: Err(e) } if poll_id == "p1" && e == "mất kết nối")
                },
            ),
            (
                WorkerCmd::LockPoll {
                    poll_id: "p1".to_string(),
                },
                |ev| {
                    matches!(ev, GuiEvent::PollLocked { poll_id, result: Err(e) } if poll_id == "p1" && e == "mất kết nối")
                },
            ),
            (
                WorkerCmd::AddPollOption {
                    poll_id: "p1".to_string(),
                    content: "Bún".to_string(),
                    voted_option_ids: vec![],
                },
                |ev| {
                    matches!(ev, GuiEvent::PollOptionAdded { poll_id, result: Err(e) } if poll_id == "p1" && e == "mất kết nối")
                },
            ),
        ];
        for (cmd, check) in &cases {
            assert!(!is_silent(cmd), "poll commands must not be silent");
            let event = poll_failure_event(cmd, "mất kết nối").expect("poll drop synthesizes");
            assert!(check(&event), "synthesized event must match the command");
        }
        assert!(poll_failure_event(
            &WorkerCmd::SendSeen {
                thread_id: "t1".to_string(),
                last_msg_id: "m1".to_string(),
                is_group: false,
            },
            "mất kết nối",
        )
        .is_none());
    }

    /// Every core-flow command must synthesize the terminal event that
    /// clears its GUI state, and no core command may be silent.
    #[test]
    fn remote_core_drops_synthesize_failure_events() {
        let cases: Vec<(WorkerCmd, fn(&GuiEvent) -> bool)> = vec![
            (
                WorkerCmd::RequestQr,
                |ev| matches!(ev, GuiEvent::QrFailed(e) if e == "mất kết nối"),
            ),
            (
                WorkerCmd::LoginPassword {
                    phone: "0912345678".to_string(),
                    pass: "mật khẩu".to_string(),
                },
                |ev| matches!(ev, GuiEvent::LoginFailed(e) if e == "mất kết nối"),
            ),
            (
                WorkerCmd::EditMessageCommit {
                    to_id: "t1".to_string(),
                    is_group: false,
                    old_msg: crate::chat::ChatMessage {
                        id: "m1".to_string(),
                        text: "cũ".to_string(),
                        ..Default::default()
                    },
                    new_text: "mới".to_string(),
                },
                |ev| {
                    matches!(ev, GuiEvent::SendFailed { thread_id, text, error, client_message_id }
                        if thread_id == "t1" && text == "mới" && error == "mất kết nối" && client_message_id.is_none())
                },
            ),
            (
                WorkerCmd::SaveMedia {
                    url: "https://example.invalid/photo.jpg".to_string(),
                    file_name: "photo.jpg".to_string(),
                    download_dir: "/home/user/Downloads".to_string(),
                    cached_path: None,
                    backup_scope: super::super::backup_media_scope(),
                },
                |ev| {
                    matches!(ev, GuiEvent::MediaSaved { url, result: Err(e) }
                        if url == "https://example.invalid/photo.jpg" && e == "mất kết nối")
                },
            ),
            (
                WorkerCmd::SwitchAccount {
                    target_uin: "123".to_string(),
                },
                |ev| matches!(ev, GuiEvent::AccountSwitchFailed(e) if e == "mất kết nối"),
            ),
        ];
        for (cmd, check) in &cases {
            assert!(!is_silent(cmd), "core commands must not be silent");
            let event = core_failure_event(cmd, "mất kết nối").expect("core drop synthesizes");
            assert!(check(&event), "synthesized event must match the command");
        }
        assert!(core_failure_event(
            &WorkerCmd::SendSeen {
                thread_id: "t1".to_string(),
                last_msg_id: "m1".to_string(),
                is_group: false,
            },
            "mất kết nối",
        )
        .is_none());
    }

    /// Every image fetch and the legacy drawer page must synthesize the
    /// terminal failure event that clears its pinned key, and none may
    /// be silent.
    #[test]
    fn image_fetch_drops_synthesize_failure_events() {
        let cases: Vec<(WorkerCmd, fn(&GuiEvent) -> bool)> = vec![
            (
                WorkerCmd::FetchStickerImage {
                    key: "stk_1_2".to_string(),
                    url: "https://example.invalid/s.png".to_string(),
                },
                |ev| {
                    matches!(ev, GuiEvent::StickerImageFailed { key, permanent: false } if key == "stk_1_2")
                },
            ),
            (
                WorkerCmd::FetchBackupImage {
                    scope: super::super::BackupMediaScope::from_wire(
                        "123".to_string(),
                        3,
                    ),
                    key: "thumb_backup_3_x".to_string(),
                    media_id: "m1".to_string(),
                },
                |ev| {
                    matches!(ev, GuiEvent::BackupImageFetched { key, result: Err(super::super::BackupImageError::Transient), .. } if key == "thumb_backup_3_x")
                },
            ),
            (
                WorkerCmd::FetchMapPreview {
                    key: "map_1".to_string(),
                    lat: 10.0,
                    lon: 106.0,
                    zoom: 15,
                    width: 300,
                    height: 170,
                },
                |ev| {
                    matches!(ev, GuiEvent::MapImageFailed { key, error } if key == "map_1" && error == "mất kết nối")
                },
            ),
            (
                WorkerCmd::LoadMediaPage {
                    request_id: 42,
                    thread_id: "t1".to_string(),
                    has: crate::store::SearchHas::Image,
                    before: None,
                    limit: 24,
                },
                |ev| {
                    matches!(ev, GuiEvent::MediaPageLoaded { request_id: 42, rows, has_more: false, error: Some(e) } if rows.is_empty() && e == "mất kết nối")
                },
            ),
        ];
        for (cmd, check) in &cases {
            assert!(!is_silent(cmd), "image fetch commands must not be silent");
            let event =
                fetch_failure_event(cmd, "mất kết nối").expect("image fetch drop synthesizes");
            assert!(check(&event), "synthesized event must match the command");
        }
        assert!(fetch_failure_event(
            &WorkerCmd::SendSeen {
                thread_id: "t1".to_string(),
                last_msg_id: "m1".to_string(),
                is_group: false,
            },
            "mất kết nối",
        )
        .is_none());
    }

    /// Every remote chat action must synthesize the terminal failure
    /// event its worker handler would send, and none may be silent.
    #[test]
    fn remote_action_drops_synthesize_failure_events() {
        let msg = || crate::chat::ChatMessage {
            id: "m1".to_string(),
            text: "chào".to_string(),
            ts: 100,
            ..Default::default()
        };
        let cases: Vec<(WorkerCmd, fn(&GuiEvent) -> bool)> = vec![
            (
                WorkerCmd::React {
                    to_id: "t1".to_string(),
                    is_group: false,
                    msg: msg(),
                    reaction: "❤".to_string(),
                },
                |ev| {
                    matches!(ev, GuiEvent::StatusUpdate(s) if s == "Thả cảm xúc thất bại: mất kết nối")
                },
            ),
            (
                WorkerCmd::DeleteForMe {
                    to_id: "t1".to_string(),
                    is_group: false,
                    msg: msg(),
                },
                |ev| {
                    matches!(ev, GuiEvent::StatusUpdate(s) if s == "Xóa tin nhắn thất bại: mất kết nối")
                },
            ),
            (
                WorkerCmd::RecallMessage {
                    to_id: "t1".to_string(),
                    is_group: false,
                    msg: msg(),
                },
                |ev| {
                    matches!(ev, GuiEvent::StatusUpdate(s) if s == "Thu hồi thất bại trên máy chủ: mất kết nối")
                },
            ),
            (
                WorkerCmd::SendSticker {
                    to_id: "t1".to_string(),
                    sticker_id: 21,
                    cate_id: 4,
                    sticker_type: 7,
                    is_group: false,
                },
                |ev| {
                    matches!(ev, GuiEvent::SendFailed { thread_id, text, error, client_message_id }
                        if thread_id == "t1" && text.is_empty() && error == "mất kết nối" && client_message_id.is_none())
                },
            ),
            (
                WorkerCmd::SearchStickers {
                    keyword: "mèo".to_string(),
                },
                |ev| {
                    matches!(ev, GuiEvent::StickerSearchResults { keyword, items }
                        if keyword == "mèo" && items.is_empty())
                },
            ),
            (
                WorkerCmd::PinMessage {
                    thread_id: "g1".to_string(),
                    is_group: true,
                    msg: msg(),
                    pin: true,
                    topic_id: "topic9".to_string(),
                },
                |ev| {
                    matches!(ev, GuiEvent::MessagePinResult { thread_id, msg_id, pin, topic_id, error }
                        if thread_id == "g1" && msg_id == "m1" && *pin && topic_id.is_empty() && error.as_deref() == Some("mất kết nối"))
                },
            ),
            (
                WorkerCmd::DownloadFile {
                    url: "https://example.invalid/doc.pdf".to_string(),
                    file_name: "doc.pdf".to_string(),
                    download_dir: "/home/user/Downloads".to_string(),
                    backup_scope: super::super::backup_media_scope(),
                },
                |ev| matches!(ev, GuiEvent::FileDownloaded(Err(e)) if e == "mất kết nối"),
            ),
            (
                WorkerCmd::MuteThread {
                    thread_id: "t1".to_string(),
                    is_group: false,
                    duration_sec: -1,
                    mute: true,
                },
                |ev| {
                    matches!(ev, GuiEvent::StatusUpdate(s) if s == "Cập nhật thông báo thất bại: mất kết nối")
                },
            ),
            (
                WorkerCmd::SetSplitPriorityInbox {
                    uin: "123".to_string(),
                    activation_gen: 4,
                    enabled: true,
                    previous: false,
                    op_seq: 2,
                },
                |ev| {
                    matches!(ev, GuiEvent::ArchivedChatStatusUpdated { uin, activation_gen, enabled, previous, op_seq, error }
                        if uin == "123" && *activation_gen == 4 && *enabled && !*previous && *op_seq == 2
                            && error.as_deref() == Some("mất kết nối"))
                },
            ),
            (
                WorkerCmd::UpdateArchivedThread {
                    uin: "123".to_string(),
                    activation_gen: 4,
                    thread_id: "g1".to_string(),
                    is_group: true,
                    archive: true,
                    previous_archived: false,
                    version: 9,
                    op_seq: 3,
                },
                |ev| {
                    matches!(ev, GuiEvent::ArchivedThreadUpdated { thread_id, archived, previous_archived, op_seq, synced_snapshot, error, .. }
                        if thread_id == "g1" && *archived && !*previous_archived && *op_seq == 3
                            && synced_snapshot.is_none() && error.as_deref() == Some("mất kết nối"))
                },
            ),
            (
                WorkerCmd::SetThreadVanish {
                    thread_id: "t1".to_string(),
                    duration_sec: 86400,
                },
                |ev| {
                    matches!(ev, GuiEvent::Toast(s) if s == "Không đổi được tin nhắn tự xoá: mất kết nối")
                },
            ),
            (
                WorkerCmd::DeleteThread {
                    thread_id: "t1".to_string(),
                    is_group: false,
                    last_cli_msg_id: "c9".to_string(),
                },
                |ev| {
                    matches!(ev, GuiEvent::ThreadDeleted { thread_id, is_group, error }
                        if thread_id == "t1" && !*is_group && error.as_deref() == Some("mất kết nối"))
                },
            ),
            (
                WorkerCmd::LeaveGroup {
                    uin: "123".to_string(),
                    activation_gen: 4,
                    group_id: "g1".to_string(),
                    silent: true,
                },
                |ev| {
                    matches!(ev, GuiEvent::GroupLeft { uin, activation_gen, group_id, success, error }
                        if uin == "123" && *activation_gen == 4 && group_id == "g1"
                            && !*success && error.as_deref() == Some("mất kết nối"))
                },
            ),
        ];
        for (cmd, check) in &cases {
            assert!(!is_silent(cmd), "remote action commands must not be silent");
            let event =
                remote_action_failure_event(cmd, "mất kết nối").expect("remote action drop synthesizes");
            assert!(check(&event), "synthesized event must match the command");
        }
        assert!(remote_action_failure_event(
            &WorkerCmd::SendSeen {
                thread_id: "t1".to_string(),
                last_msg_id: "m1".to_string(),
                is_group: false,
            },
            "mất kết nối",
        )
        .is_none());
    }

    #[test]
    fn pending_fetch_drops_synthesize_failure_events() {
        let cases: Vec<(WorkerCmd, fn(&GuiEvent) -> bool)> = vec![
            (
                WorkerCmd::TranslateMessage {
                    thread_id: "t1".to_string(),
                    msg_id: "m1".to_string(),
                    text: "chào".to_string(),
                    target_lang: "en".to_string(),
                    source_lang: "auto".to_string(),
                    generation: 3,
                },
                |ev| {
                    matches!(ev, GuiEvent::MessageTranslated { thread_id, msg_id, result: Err(e), generation }
                        if thread_id == "t1" && msg_id == "m1" && e == "mất kết nối" && *generation == 3)
                },
            ),
            (
                WorkerCmd::LookupPhone {
                    phone: "0912345678".to_string(),
                },
                |ev| matches!(ev, GuiEvent::PhoneLookupFailed(e) if e == "mất kết nối"),
            ),
            (
                WorkerCmd::FetchStickerStore,
                |ev| matches!(ev, GuiEvent::StickerStoreLoaded(packs) if packs.is_empty()),
            ),
            (
                WorkerCmd::FetchStickerPack {
                    cate_id: 4,
                    name: "Động vật".to_string(),
                },
                |ev| {
                    matches!(ev, GuiEvent::StickerPackItemsLoaded { cate_id, name, items }
                        if *cate_id == 4 && name == "Động vật" && items.is_empty())
                },
            ),
            (
                WorkerCmd::FetchZInstantCard {
                    msg_id: "m1".to_string(),
                    url: "https://example.invalid/card.html".to_string(),
                    base_card: crate::chat::OaRichCard::default(),
                },
                |ev| {
                    matches!(ev, GuiEvent::StickerImageFailed { key, permanent: false }
                        if key == "zinst_m1")
                },
            ),
            (
                WorkerCmd::SearchGifs {
                    keyword: "mèo".to_string(),
                    offset: 48,
                },
                |ev| {
                    matches!(ev, GuiEvent::GifSearchResults { keyword, offset, items }
                        if keyword == "mèo" && *offset == 48 && items.is_empty())
                },
            ),
            (
                WorkerCmd::FetchGifTrending { offset: 24 },
                |ev| {
                    matches!(ev, GuiEvent::GifTrendingLoaded { offset, items }
                        if *offset == 24 && items.is_empty())
                },
            ),
        ];
        for (cmd, check) in &cases {
            assert!(!is_silent(cmd), "pending fetches must not be silent");
            let event = pending_fetch_failure_event(cmd, "mất kết nối")
                .expect("pending fetch drop synthesizes");
            assert!(check(&event), "synthesized event must match the command");
        }
        assert!(pending_fetch_failure_event(
            &WorkerCmd::SendSeen {
                thread_id: "t1".to_string(),
                last_msg_id: "m1".to_string(),
                is_group: false,
            },
            "mất kết nối",
        )
        .is_none());
    }

    /// Every feed fetch must synthesize the terminal event that clears its
    /// loading flag, and no feed fetch may be silent.
    #[test]
    fn feed_drops_synthesize_failure_events() {
        let cases: Vec<(WorkerCmd, fn(&GuiEvent) -> bool)> = vec![
            (
                WorkerCmd::FetchSocialProfile {
                    target_uid: "u1".to_string(),
                },
                |ev| {
                    matches!(ev, GuiEvent::SocialProfileLoaded(Err(e)) if e == "mất kết nối")
                },
            ),
            (
                WorkerCmd::FetchMySocialAvatars { page: 2, count: 20 },
                |ev| {
                    matches!(ev, GuiEvent::SocialAvatarsLoaded(Err(e)) if e == "mất kết nối")
                },
            ),
            (
                WorkerCmd::FetchTimelineFeed {
                    friend_uids: vec!["u1".to_string()],
                    shared_media_by_uid: std::collections::HashMap::new(),
                },
                |ev| {
                    matches!(ev, GuiEvent::SocialTimelineLoaded(Err(e)) if e == "mất kết nối")
                },
            ),
        ];
        for (cmd, check) in &cases {
            assert!(!is_silent(cmd), "feed fetches must not be silent");
            let event = feed_failure_event(cmd, "mất kết nối").expect("feed drop synthesizes");
            assert!(check(&event), "synthesized event must match the command");
        }
        assert!(feed_failure_event(
            &WorkerCmd::SendSeen {
                thread_id: "t1".to_string(),
                last_msg_id: "m1".to_string(),
                is_group: false,
            },
            "mất kết nối",
        )
        .is_none());
    }

    #[test]
    fn write_failure_drops_synthesize_failure_events() {
        let (tx, rx) = std::sync::mpsc::channel();
        let gui_tx = crate::gui::GuiTx::new(tx, eframe::egui::Context::default());
        let cases: Vec<(WorkerCmd, fn(&GuiEvent) -> bool)> = vec![
            (
                WorkerCmd::SendMessage {
                    to_id: "t1".to_string(),
                    text: "chào".to_string(),
                    is_group: false,
                    client_message_id: "9001".to_string(),
                },
                |ev| {
                    matches!(ev, GuiEvent::SendFailed { thread_id, text, error, client_message_id }
                        if thread_id == "t1" && text == "chào" && error == DROPPED_MSG
                            && client_message_id.as_deref() == Some("9001"))
                },
            ),
            (
                WorkerCmd::SendMessage {
                    to_id: "t1".to_string(),
                    text: "chào".to_string(),
                    is_group: false,
                    client_message_id: String::new(),
                },
                |ev| {
                    matches!(ev, GuiEvent::SendFailed { thread_id, text, error, client_message_id }
                        if thread_id == "t1" && text == "chào" && error == DROPPED_MSG
                            && client_message_id.is_none())
                },
            ),
            (
                WorkerCmd::SendQuote {
                    to_id: "t1".to_string(),
                    text: "trích dẫn".to_string(),
                    quoted: crate::chat::ChatMessage::default(),
                    is_group: false,
                    client_message_id: "9002".to_string(),
                },
                |ev| {
                    matches!(ev, GuiEvent::SendFailed { thread_id, text, error, client_message_id }
                        if thread_id == "t1" && text == "trích dẫn" && error == DROPPED_MSG
                            && client_message_id.as_deref() == Some("9002"))
                },
            ),
            (
                WorkerCmd::SendGif {
                    to_id: "t1".to_string(),
                    gif: crate::chat::GifItem {
                        id: "g1".to_string(),
                        href: "https://example.invalid/g.gif".to_string(),
                        ..Default::default()
                    },
                    is_group: false,
                    client_message_id: "9003".to_string(),
                },
                |ev| {
                    matches!(ev, GuiEvent::SendFailed { thread_id, text, error, client_message_id }
                        if thread_id == "t1" && text.is_empty() && error == DROPPED_MSG
                            && client_message_id.as_deref() == Some("9003"))
                },
            ),
            (
                WorkerCmd::SendAttachments {
                    to_id: "t1".to_string(),
                    is_group: false,
                    items: vec![crate::chat::SendAttachmentItem {
                        id: 1,
                        path: std::path::PathBuf::from("/tmp/ảnh.png"),
                        kind: crate::chat::SendKind::Auto,
                    }],
                    caption: "chú thích".to_string(),
                    original_hd: false,
                },
                |ev| {
                    matches!(ev, GuiEvent::SendFailed { thread_id, text, error, client_message_id }
                        if thread_id == "t1" && text == "chú thích" && error == DROPPED_MSG
                            && client_message_id.is_none())
                },
            ),
            (
                WorkerCmd::FetchPoll {
                    poll_id: "p1".to_string(),
                },
                |ev| {
                    matches!(ev, GuiEvent::PollDetailLoaded { poll_id, result: Err(e) }
                        if poll_id == "p1" && e == DROPPED_MSG)
                },
            ),
            (
                WorkerCmd::FetchStickerImage {
                    key: "stk_1_2".to_string(),
                    url: "https://example.invalid/s.png".to_string(),
                },
                |ev| {
                    matches!(ev, GuiEvent::StickerImageFailed { key, permanent: false }
                        if key == "stk_1_2")
                },
            ),
        ];
        for (cmd, check) in &cases {
            assert!(!is_silent(cmd), "write-failure cases must not be silent");
            drop_cmd(&gui_tx, cmd);
            let event = rx
                .try_recv()
                .expect("write-failure drop synthesizes exactly one event");
            assert!(check(&event), "synthesized event must match the command");
            assert!(
                rx.try_recv().is_err(),
                "one dropped command must not synthesize a second event"
            );
        }
        let seen = WorkerCmd::SendSeen {
            thread_id: "t1".to_string(),
            last_msg_id: "m1".to_string(),
            is_group: false,
        };
        assert!(is_silent(&seen));
        assert!(send_failure_event(&seen, DROPPED_MSG).is_none());
        drop_cmd(&gui_tx, &seen);
        assert!(
            rx.try_recv().is_err(),
            "a silent command synthesizes no terminal event"
        );
    }

    /// A dropped voice send removes its recording file and directory,
    /// exactly as the worker handler settles a finished send.
    #[test]
    fn dropped_voice_cleanup_removes_recording() {
        let dir = std::env::temp_dir().join(format!(
            "ctdozlite-voice-cleanup-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("test dir creates");
        let path = dir.join("voice.aac");
        std::fs::write(&path, b"audio").expect("test voice writes");
        cleanup_dropped_voice(&path, Some(&dir));
        assert!(!path.exists(), "dropped voice file is removed");
        assert!(!dir.exists(), "dropped voice dir is removed");
    }

    /// Backup, print, update and ambient drops answer the terminal event
    /// that clears their modal flag or loading key; none of them is silent.
    #[test]
    fn modal_drops_synthesize_terminal_events() {
        let (tx, rx) = std::sync::mpsc::channel();
        let gui_tx = crate::gui::GuiTx::new(tx, eframe::egui::Context::default());
        let operation = std::sync::Arc::new(crate::gui::BackupOperation {
            account_id: "123".to_string(),
            cancelled: Default::default(),
        });
        let scope = std::sync::Arc::new(crate::gui::BackupMediaScope {
            account_id: "123".to_string(),
            generation: 4,
            retired: Default::default(),
        });
        let cases: Vec<(WorkerCmd, fn(&GuiEvent) -> bool)> = vec![
            (
                WorkerCmd::PickDesktopBackup {
                    operation: operation.clone(),
                },
                |ev| matches!(ev, GuiEvent::BackupFileSelected { path: None, .. }),
            ),
            (
                WorkerCmd::RecoverDesktopBackupKey {
                    path: std::path::PathBuf::from("/tmp/backup"),
                    operation: operation.clone(),
                },
                |ev| matches!(ev, GuiEvent::BackupKeyRecovered { result: Err(e), .. } if e == DROPPED_MSG),
            ),
            (
                WorkerCmd::ImportDesktopBackup {
                    path: std::path::PathBuf::from("/tmp/backup"),
                    key: zeroize::Zeroizing::new("k".to_string()),
                    operation: operation.clone(),
                },
                |ev| matches!(ev, GuiEvent::BackupImportFinished { result: Err(e), .. } if e == DROPPED_MSG),
            ),
            (
                WorkerCmd::ImportOwnBackup {
                    path: std::path::PathBuf::from("/tmp/backup.ctdozlite-backup"),
                    password: zeroize::Zeroizing::new("p".to_string()),
                    operation: operation.clone(),
                },
                |ev| matches!(ev, GuiEvent::OwnBackupImported { result: Err(e), .. } if e == DROPPED_MSG),
            ),
            (
                WorkerCmd::LoadPrintPreview {
                    request_id: 7,
                    url: "https://example.invalid/p.jpg".to_string(),
                    fallback_url: None,
                    backup_scope: scope.clone(),
                },
                |ev| matches!(ev, GuiEvent::PrintImageFailed { request_id: 7, error, .. } if error == DROPPED_MSG),
            ),
            (
                WorkerCmd::LoadPhotoEditorSource {
                    request_id: 8,
                    url: "https://example.invalid/p.jpg".to_string(),
                    fallback_url: None,
                    backup_scope: scope.clone(),
                },
                |ev| matches!(ev, GuiEvent::PhotoEditorSourceFailed { request_id: 8, error } if error == DROPPED_MSG),
            ),
            (
                WorkerCmd::ExecuteImagePrint {
                    request_id: 9,
                    image_bytes: std::sync::Arc::new(Vec::new()),
                    doc_name: "anh".to_string(),
                    options: Default::default(),
                },
                |ev| matches!(ev, GuiEvent::ImagePrintFinished { request_id: 9, result: Err(e) } if e == DROPPED_MSG),
            ),
            (
                WorkerCmd::ExportPrintPagePng {
                    request_id: 10,
                    image_bytes: std::sync::Arc::new(Vec::new()),
                    doc_name: "anh".to_string(),
                    options: Default::default(),
                    download_dir: "/tmp".to_string(),
                },
                |ev| matches!(ev, GuiEvent::PrintPageExported { request_id: 10, result: Err(e) } if e == DROPPED_MSG),
            ),
            (
                WorkerCmd::CheckForUpdates { silent: false },
                |ev| matches!(ev, GuiEvent::UpdateCheckFinished { result: Err(e), silent: false } if e == DROPPED_MSG),
            ),
            (
                WorkerCmd::DownloadAndApplyUpdate {
                    download_url: "https://example.invalid/app".to_string(),
                    asset_name: "app".to_string(),
                    target_version: "2.0".to_string(),
                    expected_sha256: None,
                },
                |ev| matches!(ev, GuiEvent::UpdateDownloadStatus { downloading: false, message } if message.contains(DROPPED_MSG)),
            ),
            (
                WorkerCmd::RefreshBoardPins {
                    thread_id: "t1".to_string(),
                    is_group: false,
                },
                |ev| matches!(ev, GuiEvent::BoardPinsUpdated { thread_id, topics, error: Some(e) } if thread_id == "t1" && topics.is_empty() && e == DROPPED_MSG),
            ),
            (
                WorkerCmd::FetchGroupMembers {
                    group_id: "g1".to_string(),
                },
                |ev| matches!(ev, GuiEvent::GroupMembersLoaded { group_id, members } if group_id == "g1" && members.is_empty()),
            ),
            (
                WorkerCmd::SuggestComposerStickers {
                    keyword: "mèo".to_string(),
                },
                |ev| matches!(ev, GuiEvent::ComposerStickerSuggestions { keyword, items } if keyword == "mèo" && items.is_empty()),
            ),
            (
                WorkerCmd::FetchVideoThumbnail {
                    key: "v1".to_string(),
                    url: "https://example.invalid/v.mp4".to_string(),
                },
                |ev| matches!(ev, GuiEvent::StickerImageFailed { key, permanent: false } if key == "v1"),
            ),
        ];
        for (cmd, check) in &cases {
            assert!(!is_silent(cmd), "modal commands must not be silent");
            drop_cmd(&gui_tx, cmd);
            let event = rx
                .try_recv()
                .expect("modal drop synthesizes exactly one event");
            assert!(check(&event), "synthesized event must match the command");
            assert!(
                rx.try_recv().is_err(),
                "one dropped command must not synthesize a second event"
            );
        }
        let export = WorkerCmd::ExportOwnBackup {
            dest: std::path::PathBuf::from("/tmp/out.ctdozlite-backup"),
            password: zeroize::Zeroizing::new("p".to_string()),
            operation,
        };
        drop_cmd(&gui_tx, &export);
        assert!(matches!(
            rx.try_recv(),
            Ok(GuiEvent::BackupFileSelected { path: None, .. })
        ));
        assert!(matches!(rx.try_recv(), Ok(GuiEvent::Toast(msg)) if msg == DROPPED_MSG));
    }
}
