//! Two-process IPC between the resident daemon and the GUI viewer (ADR 0005, M1).
//!
//! Framing is a `u32` little-endian length prefix followed by `serde_json`
//! bytes; one frame carries one [`Envelope`]. Transport is a Unix socket in
//! the data directory in M1. On non-Unix platforms [`connect`] always errors
//! so callers fall back to the standalone in-process path.

use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::chat::{ChatMessage, SeenEvent, Thread, TypingEvent};
use crate::gui::{CallParticipant, GuiEvent, LocalHistoryRequest, WorkerCmd};

/// Wire protocol version spoken by this build.
pub const PROTOCOL_V: u32 = 1;
/// Maximum accepted frame payload size (32 MiB).
pub const MAX_FRAME_BYTES: u32 = 32 * 1024 * 1024;

/// Largest encoded call-video access unit carried over IPC (1 MiB, the ingress
/// assembly cap). Oversize units are dropped at this boundary, never truncated.
pub const MAX_CALL_AU_BYTES: usize = 1024 * 1024;

/// Worst-case base64 length of an access unit at [`MAX_CALL_AU_BYTES`].
pub const MAX_CALL_AU_B64_CHARS: usize = MAX_CALL_AU_BYTES.div_ceil(3) * 4;

/// Encoded call AUs dropped at the IPC boundary (oversize or undecodable).
static CALL_AU_DROPPED: AtomicU64 = AtomicU64::new(0);

/// Encoded call AUs dropped at the IPC boundary so far.
pub fn call_au_dropped() -> u64 {
    CALL_AU_DROPPED.load(Ordering::Relaxed)
}

/// Records an access-unit drop without ever logging payload bytes.
fn record_call_au_drop(stream_key: &str, bytes: usize, reason: &str) {
    CALL_AU_DROPPED.fetch_add(1, Ordering::Relaxed);
    crate::logger::log_error(
        "call au",
        &format!("drop stream={stream_key} bytes={bytes} reason={reason}"),
    );
}

/// Records a batch of access-unit drops (bridge coalescing/mailbox overflow)
/// in the same counter and log path as single drops, one log line per batch.
pub(crate) fn record_call_au_drops(count: u64, reason: &str) {
    if count == 0 {
        return;
    }
    CALL_AU_DROPPED.fetch_add(count, Ordering::Relaxed);
    crate::logger::log_error(
        "call au",
        &format!("drop_many count={count} reason={reason}"),
    );
}

/// `Error.code` when a second viewer asks for the snapshot while one is attached.
pub const ERR_BUSY: &str = "Busy";
/// `Error.code` when the peer speaks another wire protocol version.
pub const ERR_UNSUPPORTED_PROTOCOL: &str = "UnsupportedProtocol";
/// `Error.code` replied (connection kept) for a frame that fails to decode.
pub const ERR_UNKNOWN_MESSAGE: &str = "UnknownMessage";

/// Socket file name, relative to the current (data) directory.
const SOCKET_FILE: &str = "ctdozlite-ipc.sock";

/// One framed message: protocol version, monotonic sequence, body.
///
/// Warning: the derived `Debug` prints the body. Never log an envelope's
/// `Debug` output for payloads that carry message text (only
/// [`WireCmd::SendMessage`] is redacted, by its manual `Debug` impl); log
/// only the message tag and the frame length instead (ADR 0005 D12).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Envelope<T> {
    pub v: u32,
    pub seq: u64,
    pub body: T,
}

/// Messages sent from the GUI viewer to the daemon.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ClientMsg {
    Hello {
        protocol: u32,
        client_version: String,
        wants_snapshot: bool,
        /// Probe intent: show the attached window (opening `open_thread`).
        /// Silent launches (hidden/logout/standalone) pass `false`.
        /// Defaulted so a pre-`want_show` GUI's Hello still decodes
        /// (`PROTOCOL_V` stays 1; absent means no show intent).
        #[serde(default)]
        want_show: bool,
        open_thread: Option<String>,
    },
    Cmd(WireCmd),
    Ping {
        nonce: u64,
    },
    Bye,
}

/// Messages sent from the daemon to the GUI viewer.
///
/// ADR 0005 freezes `Event(WireEvent)` unboxed; the large variants carry heap
/// payloads on a socket, so boxing them would only churn call sites.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum ServerMsg {
    HelloAck {
        protocol: u32,
        server_version: String,
        daemon_session: u64,
        next_seq: u64,
        client_attached: bool,
    },
    SnapshotBegin {
        account: Option<AccountInfo>,
        total_threads: usize,
    },
    SnapshotThread {
        thread: Thread,
    },
    SnapshotEnd {
        seq: u64,
    },
    Event(WireEvent),
    ShowWindow,
    OpenThread {
        thread_id: String,
    },
    Pong {
        nonce: u64,
    },
    Error {
        code: String,
        message: String,
    },
}

/// Identity of the signed-in account as announced in a snapshot.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AccountInfo {
    pub uin: String,
    pub name: String,
    pub avatar: Option<String>,
    pub send2me_id: String,
    pub is_logged_in: bool,
    pub expired: bool,
    pub epoch: u64,
}

/// Commands the GUI viewer may send to the daemon (M1 allowlist).
///
/// Tagged with `"type"` rather than `"t"` because it nests inside the
/// internally-tagged [`ClientMsg`], whose tag key would otherwise collide.
///
/// `Debug` is implemented manually (below) so `SendMessage.text` — message
/// content — never appears in logs (ADR 0005 D12).
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WireCmd {
    RefreshThreads {
        /// True for a user-triggered manual refresh (drops the cache).
        manual: bool,
    },
    LoadLocalHistory {
        request: LocalHistoryRequest,
    },
    LoadGroupHistory {
        group_id: String,
        is_group: bool,
        have: usize,
        user_initiated: bool,
    },
    SendMessage {
        to_id: String,
        text: String,
        is_group: bool,
    },
    SendSeen {
        thread_id: String,
        last_msg_id: String,
        is_group: bool,
    },
    Logout,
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
    },
    EndCall,
    InviteGroupCallMembers {
        user_ids: Vec<String>,
    },
    SetCallMediaState {
        is_on_mic: bool,
        is_on_cam: bool,
    },
    /// Runtime call device switching: mic/camera/speaker names ("" = system default)
    /// plus microphone gain in percent (`0..=200`).
    SetCallDevices {
        mic: String,
        camera: String,
        speaker: String,
        gain: u32,
        /// Noise suppression toggle pushed from the GUI viewer (absent = off).
        #[serde(default)]
        ns_enabled: bool,
        /// Call adaptation ladder toggle pushed from the GUI viewer (absent = off).
        #[serde(default)]
        adapt_enabled: bool,
    },
}

impl std::fmt::Debug for WireCmd {
    /// Redacted `Debug`: `SendMessage` prints no fields, so message text
    /// can never leak through a `{:?}` of a command (or of an enclosing
    /// `ClientMsg`/`Envelope<ClientMsg>`).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WireCmd::RefreshThreads { manual } => f
                .debug_struct("RefreshThreads")
                .field("manual", manual)
                .finish(),
            WireCmd::LoadLocalHistory { request } => f
                .debug_struct("LoadLocalHistory")
                .field("request", request)
                .finish(),
            WireCmd::LoadGroupHistory {
                group_id,
                is_group,
                have,
                user_initiated,
            } => f
                .debug_struct("LoadGroupHistory")
                .field("group_id", group_id)
                .field("is_group", is_group)
                .field("have", have)
                .field("user_initiated", user_initiated)
                .finish(),
            WireCmd::SendMessage { .. } => write!(f, "SendMessage{{..}}"),
            WireCmd::SendSeen {
                thread_id,
                last_msg_id,
                is_group,
            } => f
                .debug_struct("SendSeen")
                .field("thread_id", thread_id)
                .field("last_msg_id", last_msg_id)
                .field("is_group", is_group)
                .finish(),
            WireCmd::Logout => write!(f, "Logout"),
            WireCmd::StartCall {
                partner_id,
                partner_name,
                partner_avatar,
                is_video,
                is_group,
            } => f
                .debug_struct("StartCall")
                .field("partner_id", partner_id)
                .field("partner_name", partner_name)
                .field("partner_avatar", partner_avatar)
                .field("is_video", is_video)
                .field("is_group", is_group)
                .finish(),
            WireCmd::AnswerCall {
                accept,
                cam_start_off,
            } => f
                .debug_struct("AnswerCall")
                .field("accept", accept)
                .field("cam_start_off", cam_start_off)
                .finish(),
            WireCmd::EndCall => write!(f, "EndCall"),
            WireCmd::InviteGroupCallMembers { user_ids } => f
                .debug_struct("InviteGroupCallMembers")
                .field("user_ids", user_ids)
                .finish(),
            WireCmd::SetCallMediaState {
                is_on_mic,
                is_on_cam,
            } => f
                .debug_struct("SetCallMediaState")
                .field("is_on_mic", is_on_mic)
                .field("is_on_cam", is_on_cam)
                .finish(),
            WireCmd::SetCallDevices {
                mic,
                camera,
                speaker,
                gain,
                ns_enabled,
                adapt_enabled,
            } => f
                .debug_struct("SetCallDevices")
                .field("mic", mic)
                .field("camera", camera)
                .field("speaker", speaker)
                .field("gain", gain)
                .field("ns_enabled", ns_enabled)
                .field("adapt_enabled", adapt_enabled)
                .finish(),
        }
    }
}

/// Which [`GuiEvent`] thread-snapshot variant a [`WireEvent::Threads`] carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotKind {
    Normal,
    Live,
    Sync,
    Startup,
}

/// The M1 subset of [`GuiEvent`] that crosses the IPC boundary.
///
/// Adjacently tagged (`"type"` + `"c"` payload), unlike [`WireCmd`]:
/// serde cannot serialize a tuple variant (e.g. `StatusUpdate(String)`)
/// nested as a newtype inside the internally tagged [`ServerMsg`], so
/// the payload sits under its own content key instead of merging into
/// the outer map. The Rust API shape is the ADR 0005 sketch unchanged.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "c", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum WireEvent {
    Threads {
        kind: SnapshotKind,
        account: String,
        epoch: u64,
        threads: Vec<Thread>,
        /// Startup identity fields (fix wave): only meaningful when
        /// `kind == SnapshotKind::Startup`, where they carry the full
        /// `GuiEvent::StartupThreadsLoaded` identity that the snapshot
        /// path supplies via `AccountInfo`. Serde-defaulted so frames
        /// written before they existed still decode (same-binary lockstep
        /// keeps protocol v1 viable).
        #[serde(default)]
        name: String,
        #[serde(default)]
        avatar: Option<String>,
        #[serde(default)]
        send2me_id: String,
        #[serde(default)]
        is_logged_in: bool,
        #[serde(default)]
        expired: bool,
    },
    FriendsLoaded {
        account: String,
        epoch: u64,
        ids: Vec<String>,
    },
    MuteSnapshotSynced {
        account: String,
        epoch: u64,
        mute_map: HashMap<String, i64>,
    },
    HistoryThreadsLoaded {
        threads: Vec<Thread>,
        account_uin: String,
        epoch: u64,
    },
    LocalHistoryLoaded {
        request: LocalHistoryRequest,
        thread: Option<Thread>,
    },
    LoginSuccess {
        name: String,
        uin: String,
        avatar: Option<String>,
    },
    LoginFailed(String),
    SessionExpired(String),
    SessionUnreachable(String),
    LoggedOut,
    MessageSent {
        client_message_id: String,
        thread_id: String,
        text: String,
        msg_id: String,
    },
    AttachmentSent {
        thread_id: String,
        msg: ChatMessage,
    },
    SendFailed {
        thread_id: String,
        text: String,
        error: String,
    },
    MessageEdited {
        thread_id: String,
        old_msg_id: String,
        old_text: String,
        new_text: String,
        new_msg_id: String,
        new_ts: i64,
    },
    MessageDeleted {
        thread_id: String,
        msg_id: String,
        ts: i64,
    },
    MessageRecalled {
        thread_id: String,
        msg_id: String,
        ts: i64,
    },
    TypingEventsReceived(Vec<TypingEvent>),
    SeenEventsReceived(Vec<SeenEvent>),
    StatusUpdate(String),
    RefreshFinished {
        threads: usize,
        messages: usize,
        errors: Vec<String>,
        manual: bool,
    },
    HistoryReachedStart {
        thread_id: String,
        account_uin: String,
    },
    HistoryLoadFinished {
        thread_id: String,
        account_uin: String,
        completed: bool,
    },
    HistoryStatusUpdate {
        text: String,
        account_uin: String,
    },
    IncomingCall {
        call_id: i64,
        caller_id: String,
        caller_name: String,
        is_video: bool,
        is_group: bool,
    },
    CallStateChanged(String),
    CallRejected {
        code: i64,
        reason: String,
    },
    /// One encoded call-video access unit for the remote viewer.
    ///
    /// The payload travels as a base64 string: JSON IPC never carries raw
    /// bytes, and RGBA frames stay out of the wire entirely (the viewer
    /// decodes with the same native codec the daemon uses).
    CallVideoAu {
        /// Stable stream key, matching the viewer texture key
        /// (`call_local_video`, `call_remote_video[_N]`).
        stream_key: String,
        /// Encoded Annex-B access unit, base64 (standard alphabet).
        au_b64: String,
        /// True when the unit carries an IDR the decoder can start from.
        keyframe: bool,
        /// Monotonic per-stream unit counter; a gap means units were dropped.
        seq: u32,
        /// RTP timestamp shared by the unit's packets.
        ts: u32,
    },
    /// Live group-call roster with per-participant media flags, keyed by uid.
    CallParticipants(Vec<CallParticipant>),
}

/// Encodes one call access unit for the wire, dropping oversize payloads at
/// the IPC boundary (the cap is enforced before base64, so a rejected unit
/// never costs a wire frame).
fn call_video_au_to_wire(job: &crate::gui::CallVideoAu) -> Option<WireEvent> {
    if job.au.is_empty() {
        record_call_au_drop(&job.stream_key, 0, "empty");
        return None;
    }
    if job.au.len() > MAX_CALL_AU_BYTES {
        record_call_au_drop(&job.stream_key, job.au.len(), "oversize");
        return None;
    }
    Some(WireEvent::CallVideoAu {
        stream_key: job.stream_key.clone(),
        au_b64: B64.encode(&job.au),
        keyframe: job.keyframe,
        seq: job.seq,
        ts: job.ts,
    })
}

/// Decodes a wire access unit, enforcing the same cap on the decoded bytes.
fn decode_call_au(stream_key: &str, au_b64: &str) -> Option<Vec<u8>> {
    if au_b64.len() > MAX_CALL_AU_B64_CHARS {
        record_call_au_drop(stream_key, au_b64.len(), "oversize_b64");
        return None;
    }
    match B64.decode(au_b64) {
        Ok(au) if au.len() <= MAX_CALL_AU_BYTES => Some(au),
        Ok(au) => {
            record_call_au_drop(stream_key, au.len(), "oversize");
            None
        }
        Err(_) => {
            record_call_au_drop(stream_key, au_b64.len(), "bad_base64");
            None
        }
    }
}

impl WireEvent {
    /// Convert an in-process GUI event to its wire form.
    ///
    /// Returns `None` for events outside the M1 subset; those stay in-process.
    pub fn from_gui_event(ev: &GuiEvent) -> Option<Self> {
        Some(match ev {
            GuiEvent::ThreadsUpdated {
                account,
                epoch,
                threads,
            } => WireEvent::Threads {
                kind: SnapshotKind::Normal,
                account: account.clone(),
                epoch: *epoch,
                threads: threads.clone(),
                name: String::new(),
                avatar: None,
                send2me_id: String::new(),
                is_logged_in: false,
                expired: false,
            },
            GuiEvent::LiveThreadsUpdated {
                account,
                epoch,
                threads,
            } => WireEvent::Threads {
                kind: SnapshotKind::Live,
                account: account.clone(),
                epoch: *epoch,
                threads: threads.clone(),
                name: String::new(),
                avatar: None,
                send2me_id: String::new(),
                is_logged_in: false,
                expired: false,
            },
            GuiEvent::SyncThreadsUpdated {
                account,
                epoch,
                threads,
            } => WireEvent::Threads {
                kind: SnapshotKind::Sync,
                account: account.clone(),
                epoch: *epoch,
                threads: threads.clone(),
                name: String::new(),
                avatar: None,
                send2me_id: String::new(),
                is_logged_in: false,
                expired: false,
            },
            GuiEvent::StartupThreadsLoaded {
                account,
                epoch,
                threads,
                name,
                avatar,
                send2me_id,
                is_logged_in,
                expired,
            } => WireEvent::Threads {
                kind: SnapshotKind::Startup,
                account: account.clone(),
                epoch: *epoch,
                threads: threads.clone(),
                name: name.clone(),
                avatar: avatar.clone(),
                send2me_id: send2me_id.clone(),
                is_logged_in: *is_logged_in,
                expired: *expired,
            },
            GuiEvent::FriendsLoaded {
                account,
                epoch,
                ids,
            } => WireEvent::FriendsLoaded {
                account: account.clone(),
                epoch: *epoch,
                ids: ids.iter().cloned().collect(),
            },
            GuiEvent::MuteSnapshotSynced {
                account,
                epoch,
                mute_map,
            } => WireEvent::MuteSnapshotSynced {
                account: account.clone(),
                epoch: *epoch,
                mute_map: mute_map.clone(),
            },
            GuiEvent::HistoryThreadsLoaded {
                threads,
                account_uin,
                epoch,
            } => WireEvent::HistoryThreadsLoaded {
                threads: threads.clone(),
                account_uin: account_uin.clone(),
                epoch: *epoch,
            },
            GuiEvent::LocalHistoryLoaded { request, thread } => WireEvent::LocalHistoryLoaded {
                request: request.clone(),
                thread: thread.clone(),
            },
            GuiEvent::LoginSuccess { name, uin, avatar } => WireEvent::LoginSuccess {
                name: name.clone(),
                uin: uin.clone(),
                avatar: avatar.clone(),
            },
            GuiEvent::LoginFailed(text) => WireEvent::LoginFailed(text.clone()),
            GuiEvent::SessionExpired(text) => WireEvent::SessionExpired(text.clone()),
            GuiEvent::SessionUnreachable(text) => WireEvent::SessionUnreachable(text.clone()),
            GuiEvent::LoggedOut => WireEvent::LoggedOut,
            GuiEvent::MessageSent {
                client_message_id,
                thread_id,
                text,
                msg_id,
            } => WireEvent::MessageSent {
                client_message_id: client_message_id.clone(),
                thread_id: thread_id.clone(),
                text: text.clone(),
                msg_id: msg_id.clone(),
            },
            GuiEvent::AttachmentSent { thread_id, msg } => WireEvent::AttachmentSent {
                thread_id: thread_id.clone(),
                msg: msg.clone(),
            },
            GuiEvent::SendFailed {
                thread_id,
                text,
                error,
            } => WireEvent::SendFailed {
                thread_id: thread_id.clone(),
                text: text.clone(),
                error: error.clone(),
            },
            GuiEvent::MessageEdited {
                thread_id,
                old_msg_id,
                old_text,
                new_text,
                new_msg_id,
                new_ts,
            } => WireEvent::MessageEdited {
                thread_id: thread_id.clone(),
                old_msg_id: old_msg_id.clone(),
                old_text: old_text.clone(),
                new_text: new_text.clone(),
                new_msg_id: new_msg_id.clone(),
                new_ts: *new_ts,
            },
            GuiEvent::MessageDeleted {
                thread_id,
                msg_id,
                ts,
            } => WireEvent::MessageDeleted {
                thread_id: thread_id.clone(),
                msg_id: msg_id.clone(),
                ts: *ts,
            },
            GuiEvent::MessageRecalled {
                thread_id,
                msg_id,
                ts,
            } => WireEvent::MessageRecalled {
                thread_id: thread_id.clone(),
                msg_id: msg_id.clone(),
                ts: *ts,
            },
            GuiEvent::TypingEventsReceived(events) => {
                WireEvent::TypingEventsReceived(events.clone())
            }
            GuiEvent::SeenEventsReceived(events) => WireEvent::SeenEventsReceived(events.clone()),
            GuiEvent::StatusUpdate(text) => WireEvent::StatusUpdate(text.clone()),
            GuiEvent::RefreshFinished {
                threads,
                messages,
                errors,
                manual,
            } => WireEvent::RefreshFinished {
                threads: *threads,
                messages: *messages,
                errors: errors.clone(),
                manual: *manual,
            },
            GuiEvent::HistoryReachedStart {
                thread_id,
                account_uin,
            } => WireEvent::HistoryReachedStart {
                thread_id: thread_id.clone(),
                account_uin: account_uin.clone(),
            },
            GuiEvent::HistoryLoadFinished {
                thread_id,
                account_uin,
                completed,
            } => WireEvent::HistoryLoadFinished {
                thread_id: thread_id.clone(),
                account_uin: account_uin.clone(),
                completed: *completed,
            },
            GuiEvent::HistoryStatusUpdate { text, account_uin } => WireEvent::HistoryStatusUpdate {
                text: text.clone(),
                account_uin: account_uin.clone(),
            },
            GuiEvent::IncomingCall {
                call_id,
                caller_id,
                caller_name,
                is_video,
                is_group,
            } => WireEvent::IncomingCall {
                call_id: *call_id,
                caller_id: caller_id.clone(),
                caller_name: caller_name.clone(),
                is_video: *is_video,
                is_group: *is_group,
            },
            GuiEvent::CallStateChanged(text) => WireEvent::CallStateChanged(text.clone()),
            GuiEvent::CallRejected { code, reason } => WireEvent::CallRejected {
                code: *code,
                reason: reason.clone(),
            },
            GuiEvent::CallVideoAu(job) => call_video_au_to_wire(job)?,
            GuiEvent::CallParticipants(list) => WireEvent::CallParticipants(list.clone()),
            // In-process events (outside the M1 subset), enumerated so a
            // new `GuiEvent` variant forces a protocol review.
            GuiEvent::NotificationAuthorization { .. }
            | GuiEvent::BackupFileSelected { .. }
            | GuiEvent::BackupKeyRecovered { .. }
            | GuiEvent::BackupProgress { .. }
            | GuiEvent::BackupImportFinished { .. }
            | GuiEvent::QrReady { .. }
            | GuiEvent::QrScanned { .. }
            | GuiEvent::QrFailed(_)
            | GuiEvent::StickerSent { .. }
            | GuiEvent::AttachmentsPrepared(_)
            | GuiEvent::StickerImageReady { .. }
            | GuiEvent::StickerImageFailed { .. }
            | GuiEvent::BackupImageFetched { .. }
            | GuiEvent::ZInstantCardLoaded { .. }
            | GuiEvent::MapImageReady { .. }
            | GuiEvent::MapImageFailed { .. }
            | GuiEvent::StickerStoreLoaded(_)
            | GuiEvent::StickerPackItemsLoaded { .. }
            | GuiEvent::StickerSearchResults { .. }
            | GuiEvent::StickerSuggestKeywordsLoaded(_)
            | GuiEvent::ComposerStickerSuggestions { .. }
            | GuiEvent::LinkPreviewReady(_)
            | GuiEvent::MessageTranslated { .. }
            | GuiEvent::GroupMembersLoaded { .. }
            | GuiEvent::PhoneLookupSuccess(_)
            | GuiEvent::PhoneLookupFailed(_)
            | GuiEvent::FriendStatusChecked { .. }
            | GuiEvent::QuoteSent { .. }
            | GuiEvent::Reacted { .. }
            | GuiEvent::ReactionEventsReceived(_)
            | GuiEvent::VanishExpired { .. }
            | GuiEvent::VanishSettingChanged { .. }
            | GuiEvent::ForwardFinished { .. }
            | GuiEvent::ScreenshotCaptured { .. }
            | GuiEvent::LocalDataWiped
            | GuiEvent::ScheduledListUpdated
            | GuiEvent::SyncFinished { .. }
            | GuiEvent::UpdateCheckFinished { .. }
            | GuiEvent::UpdateDownloadStatus { .. }
            | GuiEvent::UpdateDownloadProgress { .. }
            | GuiEvent::UpdateAppliedAndRestarting(_)
            | GuiEvent::SocialProfileLoaded(_)
            | GuiEvent::SocialAvatarsLoaded(_)
            | GuiEvent::SocialTimelineLoaded(_)
            | GuiEvent::PinnedSnapshotSynced { .. }
            | GuiEvent::MuteEventsReceived { .. }
            | GuiEvent::ArchivedChatStatusSynced { .. }
            | GuiEvent::ArchivedChatStatusUpdated { .. }
            | GuiEvent::ArchivedChatListSynced { .. }
            | GuiEvent::ArchivedThreadUpdated { .. }
            | GuiEvent::PhoneSyncProgress { .. }
            | GuiEvent::PhoneSyncFinished { .. }
            | GuiEvent::MessagePinResult { .. }
            | GuiEvent::PollDetailLoaded { .. }
            | GuiEvent::PollVoted { .. }
            | GuiEvent::BoardPinsUpdated { .. }
            | GuiEvent::ProxyUpdated(_)
            | GuiEvent::FileDownloaded(_)
            | GuiEvent::MediaSaved { .. }
            | GuiEvent::PrintImageReady { .. }
            | GuiEvent::PrintImageFailed { .. }
            | GuiEvent::ImagePrintFinished { .. }
            | GuiEvent::PrintPageExported { .. }
            | GuiEvent::DocPreviewReady { .. }
            | GuiEvent::DocPreviewFailed { .. }
            | GuiEvent::BackgroundAccountActivity(_)
            | GuiEvent::AccountSwitched { .. }
            | GuiEvent::AccountSwitchFailed(_)
            | GuiEvent::GroupNoteLoaded { .. }
            | GuiEvent::GroupNoteSaved { .. }
            | GuiEvent::GroupStatsReady { .. }
            | GuiEvent::ReminderDue(_)
            | GuiEvent::ReminderListUpdated
            | GuiEvent::ScriptToast { .. }
            | GuiEvent::GroupLeft { .. }
            | GuiEvent::ScriptLogsUpdated { .. }
            | GuiEvent::GroupSummaryReady { .. }
            | GuiEvent::ThreadScriptsLoaded { .. }
            | GuiEvent::ThreadScriptSaved { .. }
            | GuiEvent::ThreadScriptRunResult { .. }
            | GuiEvent::SystemWakeDetected { .. }
            | GuiEvent::LockWatchdogTick
            | GuiEvent::ForgotLockSignedOut => return None,
            #[cfg(windows)]
            GuiEvent::SettingsSaveFailed | GuiEvent::SettingsFlushed => return None,
        })
    }

    /// Convert a wire event back into an in-process GUI event.
    pub fn into_gui_event(self) -> GuiEvent {
        match self {
            WireEvent::Threads {
                kind,
                account,
                epoch,
                mut threads,
                name,
                avatar,
                send2me_id,
                is_logged_in,
                expired,
            } => {
                // `fresh`/`settings_fresh` are serde-skipped: Normal/Live
                // payloads carry the daemon's authoritative read cursors,
                // mute settings and reactions, so stamp them fresh. Sync and
                // Startup keep whatever they decoded with.
                if matches!(kind, SnapshotKind::Normal | SnapshotKind::Live) {
                    for thread in &mut threads {
                        thread.unread.fresh = true;
                        thread.unread.settings_fresh = true;
                        for msg in &mut thread.messages {
                            msg.reaction_snapshot_fresh = msg.reaction_snapshot;
                        }
                    }
                }
                match kind {
                    SnapshotKind::Normal => GuiEvent::ThreadsUpdated {
                        account,
                        epoch,
                        threads,
                    },
                    SnapshotKind::Live => GuiEvent::LiveThreadsUpdated {
                        account,
                        epoch,
                        threads,
                    },
                    SnapshotKind::Sync => GuiEvent::SyncThreadsUpdated {
                        account,
                        epoch,
                        threads,
                    },
                    SnapshotKind::Startup => GuiEvent::StartupThreadsLoaded {
                        account,
                        epoch,
                        threads,
                        name,
                        avatar,
                        send2me_id,
                        is_logged_in,
                        expired,
                    },
                }
            }
            WireEvent::FriendsLoaded {
                account,
                epoch,
                ids,
            } => GuiEvent::FriendsLoaded {
                account,
                epoch,
                ids: ids.into_iter().collect::<HashSet<String>>(),
            },
            WireEvent::MuteSnapshotSynced {
                account,
                epoch,
                mute_map,
            } => GuiEvent::MuteSnapshotSynced {
                account,
                epoch,
                mute_map,
            },
            WireEvent::HistoryThreadsLoaded {
                threads,
                account_uin,
                epoch,
            } => GuiEvent::HistoryThreadsLoaded {
                threads,
                account_uin,
                epoch,
            },
            WireEvent::LocalHistoryLoaded { request, thread } => {
                GuiEvent::LocalHistoryLoaded { request, thread }
            }
            WireEvent::LoginSuccess { name, uin, avatar } => {
                GuiEvent::LoginSuccess { name, uin, avatar }
            }
            WireEvent::LoginFailed(text) => GuiEvent::LoginFailed(text),
            WireEvent::SessionExpired(text) => GuiEvent::SessionExpired(text),
            WireEvent::SessionUnreachable(text) => GuiEvent::SessionUnreachable(text),
            WireEvent::LoggedOut => GuiEvent::LoggedOut,
            WireEvent::MessageSent {
                client_message_id,
                thread_id,
                text,
                msg_id,
            } => GuiEvent::MessageSent {
                client_message_id,
                thread_id,
                text,
                msg_id,
            },
            WireEvent::AttachmentSent { thread_id, msg } => {
                GuiEvent::AttachmentSent { thread_id, msg }
            }
            WireEvent::SendFailed {
                thread_id,
                text,
                error,
            } => GuiEvent::SendFailed {
                thread_id,
                text,
                error,
            },
            WireEvent::MessageEdited {
                thread_id,
                old_msg_id,
                old_text,
                new_text,
                new_msg_id,
                new_ts,
            } => GuiEvent::MessageEdited {
                thread_id,
                old_msg_id,
                old_text,
                new_text,
                new_msg_id,
                new_ts,
            },
            WireEvent::MessageDeleted {
                thread_id,
                msg_id,
                ts,
            } => GuiEvent::MessageDeleted {
                thread_id,
                msg_id,
                ts,
            },
            WireEvent::MessageRecalled {
                thread_id,
                msg_id,
                ts,
            } => GuiEvent::MessageRecalled {
                thread_id,
                msg_id,
                ts,
            },
            WireEvent::TypingEventsReceived(events) => GuiEvent::TypingEventsReceived(events),
            WireEvent::SeenEventsReceived(events) => GuiEvent::SeenEventsReceived(events),
            WireEvent::StatusUpdate(text) => GuiEvent::StatusUpdate(text),
            WireEvent::RefreshFinished {
                threads,
                messages,
                errors,
                manual,
            } => GuiEvent::RefreshFinished {
                threads,
                messages,
                errors,
                manual,
            },
            WireEvent::HistoryReachedStart {
                thread_id,
                account_uin,
            } => GuiEvent::HistoryReachedStart {
                thread_id,
                account_uin,
            },
            WireEvent::HistoryLoadFinished {
                thread_id,
                account_uin,
                completed,
            } => GuiEvent::HistoryLoadFinished {
                thread_id,
                account_uin,
                completed,
            },
            WireEvent::HistoryStatusUpdate { text, account_uin } => {
                GuiEvent::HistoryStatusUpdate { text, account_uin }
            }
            WireEvent::IncomingCall {
                call_id,
                caller_id,
                caller_name,
                is_video,
                is_group,
            } => GuiEvent::IncomingCall {
                call_id,
                caller_id,
                caller_name,
                is_video,
                is_group,
            },
            WireEvent::CallStateChanged(text) => GuiEvent::CallStateChanged(text),
            WireEvent::CallRejected { code, reason } => GuiEvent::CallRejected { code, reason },
            WireEvent::CallVideoAu {
                stream_key,
                au_b64,
                keyframe,
                seq,
                ts,
            } => GuiEvent::CallVideoAu(crate::gui::CallVideoAu {
                au: decode_call_au(&stream_key, &au_b64).unwrap_or_default(),
                stream_key,
                keyframe,
                seq,
                ts,
            }),
            WireEvent::CallParticipants(list) => GuiEvent::CallParticipants(list),
        }
    }

    /// Account and epoch carried by this event, if any.
    ///
    /// The GUI viewer adopts this identity before injecting the event, so
    /// epoch-scoped handlers do not drop it as stale (ADR 0005 D8).
    pub fn account_epoch(&self) -> Option<(String, u64)> {
        match self {
            WireEvent::Threads { account, epoch, .. } => Some((account.clone(), *epoch)),
            WireEvent::FriendsLoaded { account, epoch, .. } => Some((account.clone(), *epoch)),
            WireEvent::MuteSnapshotSynced { account, epoch, .. } => Some((account.clone(), *epoch)),
            WireEvent::HistoryThreadsLoaded {
                account_uin, epoch, ..
            } => Some((account_uin.clone(), *epoch)),
            // Epoch-less by design (a new variant must review this list).
            WireEvent::LocalHistoryLoaded { .. }
            | WireEvent::LoginSuccess { .. }
            | WireEvent::LoginFailed(_)
            | WireEvent::SessionExpired(_)
            | WireEvent::SessionUnreachable(_)
            | WireEvent::LoggedOut
            | WireEvent::MessageSent { .. }
            | WireEvent::AttachmentSent { .. }
            | WireEvent::SendFailed { .. }
            | WireEvent::MessageEdited { .. }
            | WireEvent::MessageDeleted { .. }
            | WireEvent::MessageRecalled { .. }
            | WireEvent::TypingEventsReceived(_)
            | WireEvent::SeenEventsReceived(_)
            | WireEvent::StatusUpdate(_)
            | WireEvent::RefreshFinished { .. }
            | WireEvent::HistoryReachedStart { .. }
            | WireEvent::HistoryLoadFinished { .. }
            | WireEvent::HistoryStatusUpdate { .. }
            | WireEvent::IncomingCall { .. }
            | WireEvent::CallStateChanged(_)
            | WireEvent::CallRejected { .. }
            | WireEvent::CallVideoAu { .. }
            | WireEvent::CallParticipants(_) => None,
        }
    }
}

/// Translate a worker command to its wire form.
///
/// Returns `None` for commands outside the M1 allowlist.
/// `RefreshThreadsManual` maps to `RefreshThreads { manual: true }` and plain
/// `RefreshThreads` to `manual: false`, so the daemon reports the same
/// `RefreshFinished { manual }` the viewer asked for.
pub fn worker_cmd_to_wire(cmd: &WorkerCmd) -> Option<WireCmd> {
    Some(match cmd {
        WorkerCmd::RefreshThreads => WireCmd::RefreshThreads { manual: false },
        WorkerCmd::RefreshThreadsManual => WireCmd::RefreshThreads { manual: true },
        WorkerCmd::LoadLocalHistory(request) => WireCmd::LoadLocalHistory {
            request: request.clone(),
        },
        WorkerCmd::LoadGroupHistory {
            group_id,
            is_group,
            have,
            user_initiated,
        } => WireCmd::LoadGroupHistory {
            group_id: group_id.clone(),
            is_group: *is_group,
            have: *have,
            user_initiated: *user_initiated,
        },
        WorkerCmd::SendMessage {
            to_id,
            text,
            is_group,
        } => WireCmd::SendMessage {
            to_id: to_id.clone(),
            text: text.clone(),
            is_group: *is_group,
        },
        WorkerCmd::SendSeen {
            thread_id,
            is_group,
            last_msg_id,
        } => WireCmd::SendSeen {
            thread_id: thread_id.clone(),
            last_msg_id: last_msg_id.clone(),
            is_group: *is_group,
        },
        WorkerCmd::Logout => WireCmd::Logout,
        WorkerCmd::StartCall {
            partner_id,
            partner_name,
            partner_avatar,
            is_video,
            is_group,
        } => WireCmd::StartCall {
            partner_id: partner_id.clone(),
            partner_name: partner_name.clone(),
            partner_avatar: partner_avatar.clone(),
            is_video: *is_video,
            is_group: *is_group,
        },
        WorkerCmd::AnswerCall {
            accept,
            cam_start_off,
        } => WireCmd::AnswerCall {
            accept: *accept,
            cam_start_off: *cam_start_off,
        },
        WorkerCmd::EndCall => WireCmd::EndCall,
        WorkerCmd::InviteGroupCallMembers { user_ids } => WireCmd::InviteGroupCallMembers {
            user_ids: user_ids.clone(),
        },
        WorkerCmd::SetCallMediaState {
            is_on_mic,
            is_on_cam,
        } => WireCmd::SetCallMediaState {
            is_on_mic: *is_on_mic,
            is_on_cam: *is_on_cam,
        },
        WorkerCmd::SetCallDevices {
            mic,
            camera,
            speaker,
            gain,
            ns_enabled,
            adapt_enabled,
        } => WireCmd::SetCallDevices {
            mic: mic.clone(),
            camera: camera.clone(),
            speaker: speaker.clone(),
            gain: *gain,
            ns_enabled: *ns_enabled,
            adapt_enabled: *adapt_enabled,
        },
        // In-process commands (outside the M1 allowlist), enumerated so a
        // new `WorkerCmd` variant forces a protocol review.
        WorkerCmd::PickDesktopBackup { .. }
        | WorkerCmd::RecoverDesktopBackupKey { .. }
        | WorkerCmd::ImportDesktopBackup { .. }
        | WorkerCmd::ReadNotificationAuthorization { .. }
        | WorkerCmd::RequestNotificationAuthorization { .. }
        | WorkerCmd::RequestQr
        | WorkerCmd::LoginPassword { .. }
        | WorkerCmd::PollMessages { .. }
        | WorkerCmd::SyncHistory { .. }
        | WorkerCmd::SendQuote { .. }
        | WorkerCmd::Forward { .. }
        | WorkerCmd::React { .. }
        | WorkerCmd::DeleteForMe { .. }
        | WorkerCmd::RecallMessage { .. }
        | WorkerCmd::EditMessageCommit { .. }
        | WorkerCmd::SendSticker { .. }
        | WorkerCmd::PickAttachments { .. }
        | WorkerCmd::PrepareAttachments { .. }
        | WorkerCmd::SendAttachments { .. }
        | WorkerCmd::TriggerScreenshot
        | WorkerCmd::SendVoice { .. }
        | WorkerCmd::SendTyping { .. }
        | WorkerCmd::FetchStickerImage { .. }
        | WorkerCmd::FetchBackupImage { .. }
        | WorkerCmd::FetchZInstantCard { .. }
        | WorkerCmd::FetchMapPreview { .. }
        | WorkerCmd::FetchStickerStore
        | WorkerCmd::FetchStickerPack { .. }
        | WorkerCmd::SearchStickers { .. }
        | WorkerCmd::SuggestComposerStickers { .. }
        | WorkerCmd::ParseLinkPreview { .. }
        | WorkerCmd::TranslateMessage { .. }
        | WorkerCmd::LookupPhone { .. }
        | WorkerCmd::AddFriend { .. }
        | WorkerCmd::CheckFriendStatus { .. }
        | WorkerCmd::AcceptFriend { .. }
        | WorkerCmd::RejectFriend { .. }
        | WorkerCmd::UndoFriend { .. }
        | WorkerCmd::PersistThreads { .. }
        | WorkerCmd::CheckForUpdates { .. }
        | WorkerCmd::DownloadAndApplyUpdate { .. }
        | WorkerCmd::ForgetLockAndSignOutAll
        | WorkerCmd::WipeLocalData
        | WorkerCmd::PinThread { .. }
        | WorkerCmd::RefreshBoardPins { .. }
        | WorkerCmd::FetchPoll { .. }
        | WorkerCmd::VotePoll { .. }
        | WorkerCmd::PinMessage { .. }
        | WorkerCmd::MarkThreadUnread { .. }
        | WorkerCmd::MuteThread { .. }
        | WorkerCmd::HideThread { .. }
        | WorkerCmd::SetSplitPriorityInbox { .. }
        | WorkerCmd::UpdateArchivedThread { .. }
        | WorkerCmd::SetThreadVanish { .. }
        | WorkerCmd::DeleteThread { .. }
        | WorkerCmd::LeaveGroup { .. }
        | WorkerCmd::FetchSocialProfile { .. }
        | WorkerCmd::FetchGroupMembers { .. }
        | WorkerCmd::FetchMySocialAvatars { .. }
        | WorkerCmd::FetchTimelineFeed { .. }
        | WorkerCmd::SyncPhoneMessages { .. }
        | WorkerCmd::ConfirmSyncMsg { .. }
        | WorkerCmd::ResendPhoneSyncRequest { .. }
        | WorkerCmd::SetProxy { .. }
        | WorkerCmd::DownloadFile { .. }
        | WorkerCmd::SaveMedia { .. }
        | WorkerCmd::LoadPrintPreview { .. }
        | WorkerCmd::ExecuteImagePrint { .. }
        | WorkerCmd::ExportPrintPagePng { .. }
        | WorkerCmd::FetchDocPreview { .. }
        | WorkerCmd::FetchVideoThumbnail { .. }
        | WorkerCmd::SwitchAccount { .. } => return None,
    })
}

/// Translate a wire command back into a worker command for the daemon.
pub fn wire_cmd_to_worker(cmd: WireCmd) -> WorkerCmd {
    match cmd {
        WireCmd::RefreshThreads { manual: true } => WorkerCmd::RefreshThreadsManual,
        WireCmd::RefreshThreads { manual: false } => WorkerCmd::RefreshThreads,
        WireCmd::LoadLocalHistory { request } => WorkerCmd::LoadLocalHistory(request),
        WireCmd::LoadGroupHistory {
            group_id,
            is_group,
            have,
            user_initiated,
        } => WorkerCmd::LoadGroupHistory {
            group_id,
            is_group,
            have,
            user_initiated,
        },
        WireCmd::SendMessage {
            to_id,
            text,
            is_group,
        } => WorkerCmd::SendMessage {
            to_id,
            text,
            is_group,
        },
        WireCmd::SendSeen {
            thread_id,
            last_msg_id,
            is_group,
        } => WorkerCmd::SendSeen {
            thread_id,
            is_group,
            last_msg_id,
        },
        WireCmd::Logout => WorkerCmd::Logout,
        WireCmd::StartCall {
            partner_id,
            partner_name,
            partner_avatar,
            is_video,
            is_group,
        } => WorkerCmd::StartCall {
            partner_id,
            partner_name,
            partner_avatar,
            is_video,
            is_group,
        },
        WireCmd::AnswerCall {
            accept,
            cam_start_off,
        } => WorkerCmd::AnswerCall {
            accept,
            cam_start_off,
        },
        WireCmd::EndCall => WorkerCmd::EndCall,
        WireCmd::InviteGroupCallMembers { user_ids } => {
            WorkerCmd::InviteGroupCallMembers { user_ids }
        }
        WireCmd::SetCallMediaState {
            is_on_mic,
            is_on_cam,
        } => WorkerCmd::SetCallMediaState {
            is_on_mic,
            is_on_cam,
        },
        WireCmd::SetCallDevices {
            mic,
            camera,
            speaker,
            gain,
            ns_enabled,
            adapt_enabled,
        } => WorkerCmd::SetCallDevices {
            mic,
            camera,
            speaker,
            gain,
            ns_enabled,
            adapt_enabled,
        },
    }
}

/// Write one length-prefixed frame. Oversize payloads are rejected before
/// anything is written.
pub fn write_frame(writer: &mut impl Write, payload: &[u8]) -> io::Result<()> {
    if payload.len() > MAX_FRAME_BYTES as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "frame of {} bytes exceeds {} byte cap",
                payload.len(),
                MAX_FRAME_BYTES
            ),
        ));
    }
    let len = payload.len() as u32;
    writer.write_all(&len.to_le_bytes())?;
    writer.write_all(payload)?;
    writer.flush()
}

/// Read one length-prefixed frame.
///
/// An oversize length prefix is a fatal `InvalidInput` error and the body is
/// not read, so callers must close the connection (framing is lost). A decode
/// failure of the returned bytes is the caller's concern; framing itself
/// stays in sync frame by frame.
pub fn read_frame(reader: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut header = [0u8; 4];
    reader.read_exact(&mut header)?;
    let len = u32::from_le_bytes(header);
    if len > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("frame length {len} exceeds {} byte cap", MAX_FRAME_BYTES),
        ));
    }
    let mut payload = vec![0u8; len as usize];
    reader.read_exact(&mut payload)?;
    Ok(payload)
}

/// Serialize and write one envelope as a single frame.
pub fn write_envelope<T: Serialize>(
    writer: &mut impl Write,
    envelope: &Envelope<T>,
) -> io::Result<()> {
    let payload = serde_json::to_vec(envelope)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    write_frame(writer, &payload)
}

/// Read one frame and deserialize it as an envelope.
///
/// Error kinds are the caller's recovery signal: an oversize length prefix
/// is fatal (`InvalidInput`, close the connection); a decode failure
/// (malformed JSON or an unknown message tag) is recoverable (`InvalidData`):
/// the frame bytes have still been consumed exactly, so the next frame reads
/// correctly and the caller may reply and continue; an envelope whose `v` is
/// not [`PROTOCOL_V`] is `Unsupported` (fatal: a peer speaking another
/// protocol will not switch mid-connection). The version check lives here so
/// every reader (probe, bridge handshake/attach/probe, GUI client) rejects a
/// mismatched `Envelope.v` the same way; error messages carry only the frame
/// length and JSON error classification/position, never payload bytes.
pub fn read_envelope<T: DeserializeOwned>(reader: &mut impl Read) -> io::Result<Envelope<T>> {
    let payload = read_frame(reader)?;
    let envelope: Envelope<T> = serde_json::from_slice(&payload).map_err(|e| {
        // The serde message can quote payload values (D12): classification
        // and position only.
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "invalid frame of {} bytes: {:?} error at line {} column {}",
                payload.len(),
                e.classify(),
                e.line(),
                e.column()
            ),
        )
    })?;
    if envelope.v != PROTOCOL_V {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "frame of {} bytes has unsupported protocol version {}",
                payload.len(),
                envelope.v
            ),
        ));
    }
    Ok(envelope)
}

/// Listening end of the IPC socket.
#[cfg(unix)]
pub type IpcListener = std::os::unix::net::UnixListener;
/// Listening end placeholder on non-Unix platforms (binding always errors).
#[cfg(not(unix))]
pub type IpcListener = std::net::TcpListener;
/// Connected end of the IPC socket.
#[cfg(unix)]
pub type IpcStream = std::os::unix::net::UnixStream;
/// Connected end placeholder on non-Unix platforms (connecting always errors).
#[cfg(not(unix))]
pub type IpcStream = std::net::TcpStream;

/// Path of the daemon IPC socket, relative to the current (data) directory.
pub fn daemon_endpoint() -> PathBuf {
    PathBuf::from(SOCKET_FILE)
}

/// Bind the daemon IPC listener and restrict the socket file to mode `0600`.
///
/// On non-Unix platforms this always errors. The caller is responsible for
/// removing any stale socket file before binding (ADR 0005 D4).
pub fn bind_listener() -> io::Result<IpcListener> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = daemon_endpoint();
        let listener = std::os::unix::net::UnixListener::bind(&path)?;
        // D4's trust boundary is the mode: an unlocked-down socket stays unbound.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        Ok(listener)
    }
    #[cfg(not(unix))]
    {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "IPC socket is only available on Unix platforms",
        ))
    }
}

/// Connect to the daemon IPC socket.
///
/// On non-Unix platforms this always errors so callers fall back to the
/// standalone in-process path.
pub fn connect() -> io::Result<IpcStream> {
    #[cfg(unix)]
    {
        std::os::unix::net::UnixStream::connect(daemon_endpoint())
    }
    #[cfg(not(unix))]
    {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "IPC socket is only available on Unix platforms",
        ))
    }
}

/// Outcome of probing for a running daemon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeResult {
    /// A compatible daemon answered and no client is attached.
    Available,
    /// A compatible daemon answered but a client is already attached.
    Busy,
    /// Something answered with an incompatible protocol; never fall back.
    Incompatible,
    /// No daemon answered (absent socket, refused, or timeout).
    Absent,
}

/// Probe for a running daemon with a `wants_snapshot: false` hello carrying
/// the caller's show intent (`want_show`, plus the thread to open).
///
/// A compatible `HelloAck` maps to [`ProbeResult::Available`] or
/// [`ProbeResult::Busy`] depending on `client_attached`; a `Busy` error maps
/// to [`ProbeResult::Busy`] and an `UnsupportedProtocol` error (or any other
/// undecodable reply, including an envelope whose `v` is not
/// [`PROTOCOL_V`] — rejected centrally by [`read_envelope`]) to
/// [`ProbeResult::Incompatible`]. A socket that exists
/// but refuses access (`PermissionDenied`: wrong owner/mode) also maps to
/// [`ProbeResult::Incompatible`] — something is listening, so falling back
/// to a second in-process owner would double-poll. Connection failures,
/// timeouts, and a post-connect EOF (a daemon that crashed between bind
/// and answer; the trade-off that keeps crash recovery on the standalone
/// path) map to [`ProbeResult::Absent`].
///
/// `timeout` is an absolute deadline over connect + hello write + reply
/// read (each syscall only gets the time remaining), not a per-syscall
/// budget. `Duration::ZERO` is clamped to 500 ms: a zero `SO_RCVTIMEO`
/// would otherwise block forever.
pub fn probe_daemon(timeout: Duration, open_thread: Option<String>, want_show: bool) -> ProbeResult {
    let timeout = if timeout.is_zero() {
        Duration::from_millis(500)
    } else {
        timeout
    };
    let deadline = Instant::now() + timeout;
    let mut stream = match connect() {
        Ok(stream) => stream,
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            return ProbeResult::Incompatible
        }
        Err(_) => return ProbeResult::Absent,
    };
    #[cfg(unix)]
    {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return ProbeResult::Absent;
        };
        let _ = stream.set_read_timeout(Some(remaining));
        let _ = stream.set_write_timeout(Some(remaining));
    }
    // Empty/"0" ids name no conversation; never forward them as an open.
    let open_thread = open_thread.filter(|id| !id.is_empty() && id != "0");
    let hello = Envelope {
        v: PROTOCOL_V,
        seq: 0,
        body: ClientMsg::Hello {
            protocol: PROTOCOL_V,
            client_version: env!("CARGO_PKG_VERSION").to_string(),
            wants_snapshot: false,
            want_show,
            open_thread,
        },
    };
    if write_envelope(&mut stream, &hello).is_err() {
        return ProbeResult::Absent;
    }
    let reply: Envelope<ServerMsg> = loop {
        #[cfg(unix)]
        {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return ProbeResult::Absent;
            };
            let _ = stream.set_read_timeout(Some(remaining));
            let _ = stream.set_write_timeout(Some(remaining));
        }
        #[cfg(not(unix))]
        if Instant::now() >= deadline {
            return ProbeResult::Absent;
        }
        match read_envelope(&mut stream) {
            Ok(reply) => break reply,
            // Something answered but spoke gibberish: never fall back (D2).
            Err(e)
                if e.kind() == io::ErrorKind::InvalidData
                    || e.kind() == io::ErrorKind::InvalidInput
                    || e.kind() == io::ErrorKind::Unsupported =>
            {
                return ProbeResult::Incompatible
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return ProbeResult::Absent,
        }
    };
    let result = match &reply.body {
        ServerMsg::HelloAck {
            protocol,
            client_attached,
            ..
        } => {
            if *protocol != PROTOCOL_V {
                ProbeResult::Incompatible
            } else if *client_attached {
                ProbeResult::Busy
            } else {
                ProbeResult::Available
            }
        }
        ServerMsg::Error { code, .. } if code == ERR_BUSY => ProbeResult::Busy,
        _ => ProbeResult::Incompatible,
    };
    #[cfg(unix)]
    if let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        let _ = stream.set_write_timeout(Some(remaining));
        let bye = Envelope {
            v: PROTOCOL_V,
            seq: 1,
            body: ClientMsg::Bye,
        };
        let _ = write_envelope(&mut stream, &bye);
    }
    #[cfg(not(unix))]
    {
        let bye = Envelope {
            v: PROTOCOL_V,
            seq: 1,
            body: ClientMsg::Bye,
        };
        let _ = write_envelope(&mut stream, &bye);
    }
    result
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    fn pong_envelope(seq: u64, nonce: u64) -> Envelope<ServerMsg> {
        Envelope {
            v: PROTOCOL_V,
            seq,
            body: ServerMsg::Pong { nonce },
        }
    }

    #[test]
    fn pair_framing_roundtrip() {
        let (mut a, mut b) = UnixStream::pair().expect("socket pair");
        write_envelope(&mut a, &pong_envelope(7, 42)).expect("write frame");

        let decoded: Envelope<ServerMsg> = read_envelope(&mut b).expect("read frame should decode");
        assert_eq!(decoded.v, PROTOCOL_V);
        assert_eq!(decoded.seq, 7);
        assert!(
            matches!(decoded.body, ServerMsg::Pong { nonce: 42 }),
            "expected Pong(42), got {:?}",
            decoded.body
        );

        // Back-to-back frames stay separate.
        write_envelope(&mut a, &pong_envelope(8, 43)).expect("write second frame");
        write_envelope(&mut a, &pong_envelope(9, 44)).expect("write third frame");
        for (seq, nonce) in [(8, 43), (9, 44)] {
            let decoded: Envelope<ServerMsg> =
                read_envelope(&mut b).expect("read queued frame should decode");
            assert_eq!(decoded.seq, seq);
            assert!(matches!(decoded.body, ServerMsg::Pong { nonce: n } if n == nonce));
        }
    }

    #[test]
    fn oversize_length_rejected() {
        let (mut a, mut b) = UnixStream::pair().expect("socket pair");
        let oversize = MAX_FRAME_BYTES + 1;
        a.write_all(&oversize.to_le_bytes())
            .expect("write oversize header");

        let err = read_frame(&mut b).expect_err("oversize frame must be rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        let big = vec![0u8; MAX_FRAME_BYTES as usize + 1];
        let err = write_frame(&mut a, &big).expect_err("oversize write must be rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn partial_read_split_across_writes() {
        let (a, mut b) = UnixStream::pair().expect("socket pair");
        let expected: Envelope<ServerMsg> = pong_envelope(3, 99);
        let payload = serde_json::to_vec(&expected).expect("envelope serializes to JSON payload");

        let mut writer = a.try_clone().expect("clone writer end");
        let writer_thread = std::thread::spawn(move || {
            let mut frame = (payload.len() as u32).to_le_bytes().to_vec();
            frame.extend_from_slice(&payload);
            for chunk in frame.chunks(3) {
                writer.write_all(chunk).expect("write chunk");
                writer.flush().expect("flush chunk");
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        });

        let decoded_bytes = read_frame(&mut b).expect("split frame should reassemble");
        writer_thread.join().expect("writer thread panicked");
        let decoded: Envelope<ServerMsg> =
            serde_json::from_slice(&decoded_bytes).expect("reassembled payload decodes");
        assert_eq!(decoded.seq, 3);
        assert!(matches!(decoded.body, ServerMsg::Pong { nonce: 99 }));
    }

    #[test]
    fn unknown_tag_frame_errors_and_framing_stays_in_sync() {
        let (mut a, mut b) = UnixStream::pair().expect("socket pair");

        let bogus = serde_json::json!({
            "v": PROTOCOL_V,
            "seq": 1,
            "body": { "t": "no_such_server_message", "surprise": true }
        });
        let bogus_bytes = serde_json::to_vec(&bogus).expect("bogus JSON serializes");
        write_frame(&mut a, &bogus_bytes).expect("write bogus frame");
        write_envelope(&mut a, &pong_envelope(2, 7)).expect("write good frame");

        let err = read_envelope::<ServerMsg>(&mut b)
            .expect_err("unknown tag must decode to Err, not panic");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let decoded: Envelope<ServerMsg> =
            read_envelope(&mut b).expect("frame after bogus one should decode");
        assert_eq!(decoded.seq, 2);
        assert!(
            matches!(decoded.body, ServerMsg::Pong { nonce: 7 }),
            "expected Pong(7), got {:?}",
            decoded.body
        );
    }

    #[test]
    fn decode_error_never_quotes_payload_values() {
        let (mut a, mut b) = UnixStream::pair().expect("socket pair");
        let secret = "super-secret-payload";
        let bogus = serde_json::json!({
            "v": PROTOCOL_V,
            "seq": 1,
            "body": { "t": "pong", "nonce": secret }
        });
        write_frame(
            &mut a,
            &serde_json::to_vec(&bogus).expect("bogus JSON serializes"),
        )
        .expect("write bogus frame");

        let err = read_envelope::<ServerMsg>(&mut b).expect_err("wrong nonce type must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(
            !err.to_string().contains(secret),
            "serde message must not leak payload text: {err}"
        );
        assert!(
            err.to_string().contains("line"),
            "error position is kept: {err}"
        );
    }

    #[test]
    fn nested_envelope_and_event_roundtrip() {
        let thread = Thread {
            id: "t1".to_string(),
            ..Default::default()
        };
        let server_env: Envelope<ServerMsg> = Envelope {
            v: PROTOCOL_V,
            seq: 5,
            body: ServerMsg::Event(WireEvent::Threads {
                kind: SnapshotKind::Startup,
                account: "123".to_string(),
                epoch: 9,
                threads: vec![thread],
                name: "An".to_string(),
                avatar: Some("a.png".to_string()),
                send2me_id: "s2m".to_string(),
                is_logged_in: true,
                expired: false,
            }),
        };
        let bytes = serde_json::to_vec(&server_env).expect("server envelope serializes");
        let decoded: Envelope<ServerMsg> =
            serde_json::from_slice(&bytes).expect("server envelope decodes");
        match &decoded.body {
            ServerMsg::Event(WireEvent::Threads {
                kind,
                account,
                epoch,
                threads,
                name,
                avatar,
                send2me_id,
                is_logged_in,
                expired,
            }) => {
                assert_eq!(*kind, SnapshotKind::Startup);
                assert_eq!(account, "123");
                assert_eq!(*epoch, 9);
                assert_eq!(threads.len(), 1);
                assert_eq!(threads[0].id, "t1");
                assert_eq!(name, "An");
                assert_eq!(avatar.as_deref(), Some("a.png"));
                assert_eq!(send2me_id, "s2m");
                assert!(is_logged_in);
                assert!(!expired);
            }
            other => panic!("expected Event(Threads), got {other:?}"),
        }

        let client_env: Envelope<ClientMsg> = Envelope {
            v: PROTOCOL_V,
            seq: 1,
            body: ClientMsg::Cmd(WireCmd::SendMessage {
                to_id: "t1".to_string(),
                text: "chào".to_string(),
                is_group: false,
            }),
        };
        let bytes = serde_json::to_vec(&client_env).expect("client envelope serializes");
        let decoded: Envelope<ClientMsg> =
            serde_json::from_slice(&bytes).expect("client envelope decodes");
        match &decoded.body {
            ClientMsg::Cmd(WireCmd::SendMessage {
                to_id,
                text,
                is_group,
            }) => {
                assert_eq!(to_id, "t1");
                assert_eq!(text, "chào");
                assert!(!is_group);
            }
            other => panic!("expected Cmd(SendMessage), got {other:?}"),
        }

        let unit_client: Envelope<ClientMsg> = Envelope {
            v: PROTOCOL_V,
            seq: 2,
            body: ClientMsg::Cmd(WireCmd::RefreshThreads { manual: true }),
        };
        let bytes = serde_json::to_vec(&unit_client).expect("unit cmd serializes");
        let decoded: Envelope<ClientMsg> =
            serde_json::from_slice(&bytes).expect("unit cmd decodes");
        assert!(
            matches!(
                decoded.body,
                ClientMsg::Cmd(WireCmd::RefreshThreads { manual: true })
            ),
            "expected Cmd(RefreshThreads{{manual:true}}), got {:?}",
            decoded.body
        );

        let unit_server: Envelope<ServerMsg> = Envelope {
            v: PROTOCOL_V,
            seq: 6,
            body: ServerMsg::Event(WireEvent::LoggedOut),
        };
        let bytes = serde_json::to_vec(&unit_server).expect("unit event serializes");
        let decoded: Envelope<ServerMsg> =
            serde_json::from_slice(&bytes).expect("unit event decodes");
        assert!(
            matches!(decoded.body, ServerMsg::Event(WireEvent::LoggedOut)),
            "expected Event(LoggedOut), got {:?}",
            decoded.body
        );
    }

    #[test]
    fn nested_tuple_variants_roundtrip() {
        // Tuple variants nested inside the internally-tagged `ServerMsg`.
        for wire in [
            WireEvent::StatusUpdate("xin chào".to_string()),
            WireEvent::LoginFailed("sai mật khẩu".to_string()),
            WireEvent::TypingEventsReceived(vec![TypingEvent {
                thread_id: "t1".to_string(),
                uid: "u1".to_string(),
                is_typing: true,
            }]),
            WireEvent::SeenEventsReceived(vec![SeenEvent {
                thread_id: "t1".to_string(),
                uid: "u1".to_string(),
                seen_ts: 7,
            }]),
        ] {
            let expected: Envelope<ServerMsg> = Envelope {
                v: PROTOCOL_V,
                seq: 11,
                body: ServerMsg::Event(wire),
            };
            let bytes =
                serde_json::to_vec(&expected).expect("tuple-variant envelope serializes");
            let decoded: Envelope<ServerMsg> =
                serde_json::from_slice(&bytes).expect("tuple-variant envelope decodes");
            assert_eq!(
                format!("{:?}", decoded.body),
                format!("{:?}", expected.body),
                "tuple variant must survive the nested roundtrip"
            );
        }
    }

    #[test]
    fn call_video_au_travels_as_base64_string_and_roundtrips() {
        let au = vec![0u8, 0, 0, 1, 0x65, 0x88, 0x84];
        let gui_event = GuiEvent::CallVideoAu(crate::gui::CallVideoAu {
            stream_key: "call_remote_video_2".to_string(),
            au: au.clone(),
            keyframe: true,
            seq: 9,
            ts: 123_456,
        });
        let wire = WireEvent::from_gui_event(&gui_event).expect("call AU maps to wire");
        let json = serde_json::to_value(ServerMsg::Event(wire.clone())).expect("AU serializes");
        assert_eq!(json["type"], "call_video_au");
        let encoded = json["c"]["au_b64"]
            .as_str()
            .expect("AU bytes must travel as a base64 string");
        assert_eq!(B64.decode(encoded).expect("valid base64"), au);
        assert!(
            !json.to_string().contains("[0,0,0,1"),
            "JSON must never carry the AU as a byte array"
        );
        match wire.into_gui_event() {
            GuiEvent::CallVideoAu(job) => {
                assert_eq!(job.stream_key, "call_remote_video_2");
                assert_eq!(job.au, au);
                assert!(job.keyframe);
                assert_eq!(job.seq, 9);
                assert_eq!(job.ts, 123_456);
            }
            _ => panic!("expected call AU back"),
        }
    }

    #[test]
    fn oversize_call_au_is_dropped_at_the_ipc_boundary() {
        let gui_event = GuiEvent::CallVideoAu(crate::gui::CallVideoAu {
            stream_key: "call_local_video".to_string(),
            au: vec![0u8; MAX_CALL_AU_BYTES + 1],
            keyframe: true,
            seq: 0,
            ts: 0,
        });
        assert!(
            WireEvent::from_gui_event(&gui_event).is_none(),
            "the frame cap drops oversize AUs instead of truncating them"
        );
        assert!(decode_call_au("call_local_video", "not base64!").is_none());
    }

    #[test]
    fn gui_event_and_worker_cmd_conversion_roundtrip() {
        let gui_event = GuiEvent::ThreadsUpdated {
            account: "123".to_string(),
            epoch: 4,
            threads: vec![Thread::default()],
        };
        let wire = WireEvent::from_gui_event(&gui_event).expect("ThreadsUpdated maps to wire");
        assert_eq!(
            wire.account_epoch(),
            Some(("123".to_string(), 4)),
            "epoch-carrying event reports its account and epoch"
        );
        assert!(
            matches!(wire.into_gui_event(), GuiEvent::ThreadsUpdated { .. }),
            "wire Threads(Normal) maps back to ThreadsUpdated"
        );
        assert!(
            WireEvent::from_gui_event(&GuiEvent::QrFailed("boom".to_string())).is_none(),
            "non-M1 events stay in-process"
        );

        let participants = vec![CallParticipant {
            uid: "u1".to_string(),
            name: "Bình".to_string(),
            speaking: false,
            has_video: true,
        }];
        let wire = WireEvent::from_gui_event(&GuiEvent::CallParticipants(participants.clone()))
            .expect("CallParticipants maps to wire");
        match wire.into_gui_event() {
            GuiEvent::CallParticipants(back) => {
                assert_eq!(back, participants, "participant roster survives the roundtrip")
            }
            _ => panic!("expected CallParticipants back"),
        }

        let worker_cmd = WorkerCmd::SendMessage {
            to_id: "t1".to_string(),
            text: "hi".to_string(),
            is_group: true,
        };
        let wire_cmd = worker_cmd_to_wire(&worker_cmd).expect("SendMessage is allowlisted");
        let back = wire_cmd_to_worker(wire_cmd);
        assert!(
            matches!(back, WorkerCmd::SendMessage { ref to_id, ref text, is_group: true } if to_id == "t1" && text == "hi"),
            "SendMessage survives the worker/wire roundtrip"
        );
        assert!(
            worker_cmd_to_wire(&WorkerCmd::RequestQr).is_none(),
            "non-allowlisted commands do not cross the wire"
        );

        // Refresh manual flag survives the roundtrip both ways.
        assert!(matches!(
            worker_cmd_to_wire(&WorkerCmd::RefreshThreads),
            Some(WireCmd::RefreshThreads { manual: false })
        ));
        assert!(matches!(
            wire_cmd_to_worker(WireCmd::RefreshThreads { manual: false }),
            WorkerCmd::RefreshThreads
        ));
        assert!(matches!(
            worker_cmd_to_wire(&WorkerCmd::RefreshThreadsManual),
            Some(WireCmd::RefreshThreads { manual: true })
        ));
        assert!(matches!(
            wire_cmd_to_worker(WireCmd::RefreshThreads { manual: true }),
            WorkerCmd::RefreshThreadsManual
        ));

        // into_gui_event stamps fresh/settings_fresh for Normal/Live
        // threads only: never for Sync (excluded from the blanket stamp)
        // or Startup snapshot threads.
        for (kind, stamped) in [
            (SnapshotKind::Normal, true),
            (SnapshotKind::Live, true),
            (SnapshotKind::Sync, false),
            (SnapshotKind::Startup, false),
        ] {
            let wire = WireEvent::Threads {
                kind,
                account: "123".to_string(),
                epoch: 4,
                threads: vec![Thread::default()],
                name: String::new(),
                avatar: None,
                send2me_id: String::new(),
                is_logged_in: false,
                expired: false,
            };
            let gui = wire.into_gui_event();
            let threads = match &gui {
                GuiEvent::ThreadsUpdated { threads, .. }
                | GuiEvent::LiveThreadsUpdated { threads, .. }
                | GuiEvent::SyncThreadsUpdated { threads, .. }
                | GuiEvent::StartupThreadsLoaded { threads, .. } => threads,
                _ => panic!("expected a threads event"),
            };
            assert_eq!(threads[0].unread.fresh, stamped, "fresh for {kind:?}");
            assert_eq!(
                threads[0].unread.settings_fresh, stamped,
                "settings_fresh for {kind:?}"
            );
        }
    }

    fn sample_thread(id: &str) -> Thread {
        Thread {
            id: id.to_string(),
            ..Default::default()
        }
    }

    fn sample_threads_wire(
        kind: SnapshotKind,
        threads: Vec<Thread>,
    ) -> WireEvent {
        WireEvent::Threads {
            kind,
            account: "123".to_string(),
            epoch: 4,
            threads,
            name: String::new(),
            avatar: None,
            send2me_id: String::new(),
            is_logged_in: false,
            expired: false,
        }
    }

    fn all_wire_events() -> Vec<WireEvent> {
        vec![
            WireEvent::Threads {
                kind: SnapshotKind::Startup,
                account: "123".to_string(),
                epoch: 4,
                threads: vec![sample_thread("t1")],
                name: "An".to_string(),
                avatar: Some("a.png".to_string()),
                send2me_id: "s2m".to_string(),
                is_logged_in: true,
                expired: true,
            },
            WireEvent::FriendsLoaded {
                account: "123".to_string(),
                epoch: 4,
                ids: vec!["u1".to_string(), "u2".to_string()],
            },
            WireEvent::MuteSnapshotSynced {
                account: "123".to_string(),
                epoch: 4,
                mute_map: [("t1".to_string(), -1)].into_iter().collect(),
            },
            WireEvent::HistoryThreadsLoaded {
                threads: vec![sample_thread("t2")],
                account_uin: "123".to_string(),
                epoch: 4,
            },
            WireEvent::LocalHistoryLoaded {
                request: LocalHistoryRequest::new("123", "t1", 4, 1),
                thread: Some(sample_thread("t1")),
            },
            WireEvent::LoginSuccess {
                name: "An".to_string(),
                uin: "123".to_string(),
                avatar: Some("a.png".to_string()),
            },
            WireEvent::LoginFailed("sai".to_string()),
            WireEvent::SessionExpired("hết hạn".to_string()),
            WireEvent::SessionUnreachable("không tới được".to_string()),
            WireEvent::LoggedOut,
            WireEvent::MessageSent {
                client_message_id: "c1".to_string(),
                thread_id: "t1".to_string(),
                text: "chào".to_string(),
                msg_id: "m1".to_string(),
            },
            WireEvent::AttachmentSent {
                thread_id: "t1".to_string(),
                msg: ChatMessage {
                    id: "m2".to_string(),
                    text: "ảnh".to_string(),
                    ..Default::default()
                },
            },
            WireEvent::SendFailed {
                thread_id: "t1".to_string(),
                text: "chào".to_string(),
                error: "lỗi mạng".to_string(),
            },
            WireEvent::MessageEdited {
                thread_id: "t1".to_string(),
                old_msg_id: "m1".to_string(),
                old_text: "cũ".to_string(),
                new_text: "mới".to_string(),
                new_msg_id: "m3".to_string(),
                new_ts: 99,
            },
            WireEvent::MessageDeleted {
                thread_id: "t1".to_string(),
                msg_id: "m1".to_string(),
                ts: 100,
            },
            WireEvent::MessageRecalled {
                thread_id: "t1".to_string(),
                msg_id: "m1".to_string(),
                ts: 101,
            },
            WireEvent::TypingEventsReceived(vec![TypingEvent {
                thread_id: "t1".to_string(),
                uid: "u1".to_string(),
                is_typing: true,
            }]),
            WireEvent::SeenEventsReceived(vec![SeenEvent {
                thread_id: "t1".to_string(),
                uid: "u1".to_string(),
                seen_ts: 7,
            }]),
            WireEvent::StatusUpdate("xin chào".to_string()),
            WireEvent::RefreshFinished {
                threads: 3,
                messages: 42,
                errors: vec!["e1".to_string()],
                manual: true,
            },
            WireEvent::HistoryReachedStart {
                thread_id: "t1".to_string(),
                account_uin: "123".to_string(),
            },
            WireEvent::HistoryLoadFinished {
                thread_id: "t1".to_string(),
                account_uin: "123".to_string(),
                completed: true,
            },
            WireEvent::HistoryStatusUpdate {
                text: "đang tải".to_string(),
                account_uin: "123".to_string(),
            },
            WireEvent::IncomingCall {
                call_id: 5,
                caller_id: "u1".to_string(),
                caller_name: "Bình".to_string(),
                is_video: true,
                is_group: false,
            },
            WireEvent::CallStateChanged("đang đổ chuông".to_string()),
            WireEvent::CallRejected {
                code: 486,
                reason: "bận".to_string(),
            },
            WireEvent::CallVideoAu {
                stream_key: "call_remote_video".to_string(),
                au_b64: B64.encode([0u8, 0, 0, 1, 0x65, 0x88]),
                keyframe: true,
                seq: 7,
                ts: 90_000,
            },
            WireEvent::CallParticipants(vec![CallParticipant {
                uid: "u1".to_string(),
                name: "Bình".to_string(),
                speaking: true,
                has_video: false,
            }]),
        ]
    }

    fn all_wire_cmds() -> Vec<WireCmd> {
        vec![
            WireCmd::RefreshThreads { manual: true },
            WireCmd::LoadLocalHistory {
                request: LocalHistoryRequest::new("123", "t1", 4, 1),
            },
            WireCmd::LoadGroupHistory {
                group_id: "g1".to_string(),
                is_group: true,
                have: 300,
                user_initiated: true,
            },
            WireCmd::SendMessage {
                to_id: "t1".to_string(),
                text: "chào bí mật".to_string(),
                is_group: false,
            },
            WireCmd::SendSeen {
                thread_id: "t1".to_string(),
                last_msg_id: "m1".to_string(),
                is_group: false,
            },
            WireCmd::Logout,
            WireCmd::StartCall {
                partner_id: "u1".to_string(),
                partner_name: "Bình".to_string(),
                partner_avatar: Some("b.png".to_string()),
                is_video: true,
                is_group: false,
            },
            WireCmd::AnswerCall {
                accept: true,
                cam_start_off: false,
            },
            WireCmd::EndCall,
            WireCmd::InviteGroupCallMembers {
                user_ids: vec!["u1".to_string()],
            },
            WireCmd::SetCallMediaState {
                is_on_mic: true,
                is_on_cam: false,
            },
            WireCmd::SetCallDevices {
                mic: "Micro USB".to_string(),
                camera: "Camera 0".to_string(),
                speaker: "Loa USB".to_string(),
                gain: 120,
                ns_enabled: true,
                adapt_enabled: false,
            },
        ]
    }

    fn assert_server_roundtrip(body: ServerMsg) {
        let env: Envelope<ServerMsg> = Envelope {
            v: PROTOCOL_V,
            seq: 42,
            body,
        };
        let bytes = serde_json::to_vec(&env).expect("envelope serializes");
        let decoded: Envelope<ServerMsg> =
            serde_json::from_slice(&bytes).expect("envelope decodes");
        assert_eq!(decoded.v, PROTOCOL_V);
        assert_eq!(decoded.seq, 42);
        assert_eq!(
            serde_json::to_value(&decoded).expect("decoded to value"),
            serde_json::to_value(&env).expect("original to value"),
        );
    }

    fn assert_client_roundtrip(body: ClientMsg) {
        let env: Envelope<ClientMsg> = Envelope {
            v: PROTOCOL_V,
            seq: 42,
            body,
        };
        let bytes = serde_json::to_vec(&env).expect("envelope serializes");
        let decoded: Envelope<ClientMsg> =
            serde_json::from_slice(&bytes).expect("envelope decodes");
        assert_eq!(decoded.v, PROTOCOL_V);
        assert_eq!(decoded.seq, 42);
        assert_eq!(
            serde_json::to_value(&decoded).expect("decoded to value"),
            serde_json::to_value(&env).expect("original to value"),
        );
    }

    #[test]
    fn every_wire_event_variant_roundtrips() {
        let events = all_wire_events();
        assert_eq!(events.len(), 28, "WireEvent variant count changed; extend this test");
        for wire in events {
            assert_server_roundtrip(ServerMsg::Event(wire));
        }
    }

    #[test]
    fn every_wire_cmd_variant_roundtrips() {
        let cmds = all_wire_cmds();
        assert_eq!(cmds.len(), 12, "WireCmd variant count changed; extend this test");
        for wire in cmds {
            assert_client_roundtrip(ClientMsg::Cmd(wire));
        }
    }

    #[test]
    fn client_and_server_message_variants_roundtrip() {
        for body in [
            ClientMsg::Hello {
                protocol: PROTOCOL_V,
                client_version: "1.0".to_string(),
                wants_snapshot: true,
                want_show: false,
                open_thread: Some("t1".to_string()),
            },
            ClientMsg::Ping { nonce: 9 },
            ClientMsg::Bye,
        ] {
            assert_client_roundtrip(body);
        }
        for body in [
            ServerMsg::HelloAck {
                protocol: PROTOCOL_V,
                server_version: "1.0".to_string(),
                daemon_session: 7,
                next_seq: 8,
                client_attached: false,
            },
            ServerMsg::SnapshotBegin {
                account: Some(AccountInfo {
                    uin: "123".to_string(),
                    name: "An".to_string(),
                    avatar: None,
                    send2me_id: "s2m".to_string(),
                    is_logged_in: true,
                    expired: false,
                    epoch: 4,
                }),
                total_threads: 2,
            },
            ServerMsg::SnapshotThread {
                thread: sample_thread("t1"),
            },
            ServerMsg::SnapshotEnd { seq: 41 },
            ServerMsg::Event(WireEvent::LoggedOut),
            ServerMsg::ShowWindow,
            ServerMsg::OpenThread {
                thread_id: "t1".to_string(),
            },
            ServerMsg::Pong { nonce: 9 },
            ServerMsg::Error {
                code: ERR_BUSY.to_string(),
                message: "bận".to_string(),
            },
        ] {
            assert_server_roundtrip(body);
        }
    }

    #[test]
    fn err_code_literals_are_pinned() {
        assert_eq!(ERR_BUSY, "Busy");
        assert_eq!(ERR_UNSUPPORTED_PROTOCOL, "UnsupportedProtocol");
        assert_eq!(ERR_UNKNOWN_MESSAGE, "UnknownMessage");
    }

    #[test]
    fn snapshot_kind_serde_names() {
        for (kind, name) in [
            (SnapshotKind::Normal, "normal"),
            (SnapshotKind::Live, "live"),
            (SnapshotKind::Sync, "sync"),
            (SnapshotKind::Startup, "startup"),
        ] {
            let json = serde_json::to_value(kind).expect("kind serializes");
            assert_eq!(json, serde_json::json!(name));
            let back: SnapshotKind =
                serde_json::from_value(json).expect("kind decodes");
            assert_eq!(back, kind);
        }
    }

    #[test]
    fn account_epoch_arms_spot_check() {
        assert_eq!(
            sample_threads_wire(SnapshotKind::Normal, vec![]).account_epoch(),
            Some(("123".to_string(), 4))
        );
        assert_eq!(
            WireEvent::FriendsLoaded {
                account: "123".to_string(),
                epoch: 4,
                ids: vec![],
            }
            .account_epoch(),
            Some(("123".to_string(), 4))
        );
        assert_eq!(
            WireEvent::MuteSnapshotSynced {
                account: "123".to_string(),
                epoch: 4,
                mute_map: HashMap::new(),
            }
            .account_epoch(),
            Some(("123".to_string(), 4))
        );
        assert_eq!(
            WireEvent::HistoryThreadsLoaded {
                threads: vec![],
                account_uin: "123".to_string(),
                epoch: 4,
            }
            .account_epoch(),
            Some(("123".to_string(), 4))
        );
        for wire in [
            WireEvent::LocalHistoryLoaded {
                request: LocalHistoryRequest::new("123", "t1", 4, 1),
                thread: None,
            },
            WireEvent::LoginSuccess {
                name: "An".to_string(),
                uin: "123".to_string(),
                avatar: None,
            },
            WireEvent::StatusUpdate("x".to_string()),
            WireEvent::LoggedOut,
        ] {
            assert_eq!(wire.account_epoch(), None, "epoch-less: {wire:?}");
        }
    }

    #[test]
    fn startup_identity_survives_gui_conversion() {
        let gui_event = GuiEvent::StartupThreadsLoaded {
            account: "123".to_string(),
            epoch: 7,
            threads: vec![sample_thread("t1")],
            name: "An".to_string(),
            avatar: Some("a.png".to_string()),
            send2me_id: "s2m".to_string(),
            is_logged_in: true,
            expired: false,
        };
        let wire = WireEvent::from_gui_event(&gui_event).expect("Startup maps to wire");
        match &wire {
            WireEvent::Threads {
                kind,
                name,
                avatar,
                send2me_id,
                is_logged_in,
                expired,
                ..
            } => {
                assert_eq!(*kind, SnapshotKind::Startup);
                assert_eq!(name, "An");
                assert_eq!(avatar.as_deref(), Some("a.png"));
                assert_eq!(send2me_id, "s2m");
                assert!(is_logged_in);
                assert!(!expired);
            }
            other => panic!("expected Threads, got {other:?}"),
        }
        assert_eq!(wire.account_epoch(), Some(("123".to_string(), 7)));
        match wire.into_gui_event() {
            GuiEvent::StartupThreadsLoaded {
                account,
                epoch,
                name,
                avatar,
                send2me_id,
                is_logged_in,
                expired,
                ..
            } => {
                assert_eq!(account, "123");
                assert_eq!(epoch, 7);
                assert_eq!(name, "An");
                assert_eq!(avatar.as_deref(), Some("a.png"));
                assert_eq!(send2me_id, "s2m");
                assert!(is_logged_in);
                assert!(!expired);
            }
            _other => panic!("expected StartupThreadsLoaded, got a different GuiEvent"),
        }
    }

    #[test]
    fn threads_without_identity_fields_still_decode() {
        // Frames written before the Startup identity fields existed.
        let json = serde_json::json!({
            "type": "threads",
            "c": {
                "kind": "startup",
                "account": "123",
                "epoch": 4,
                "threads": []
            }
        });
        let wire: WireEvent = serde_json::from_value(json).expect("old frame decodes");
        match wire {
            WireEvent::Threads {
                name,
                avatar,
                send2me_id,
                is_logged_in,
                expired,
                ..
            } => {
                assert!(name.is_empty());
                assert!(avatar.is_none());
                assert!(send2me_id.is_empty());
                assert!(!is_logged_in);
                assert!(!expired);
            }
            other => panic!("expected Threads, got {other:?}"),
        }
    }

    #[test]
    fn reaction_snapshot_fresh_stamping() {
        let snap_msg = ChatMessage {
            id: "m1".to_string(),
            reaction_snapshot: true,
            ..Default::default()
        };
        let plain_msg = ChatMessage {
            id: "m2".to_string(),
            ..Default::default()
        };
        let thread = Thread {
            id: "t1".to_string(),
            messages: vec![snap_msg, plain_msg],
            ..Default::default()
        };
        for (kind, stamped) in [
            (SnapshotKind::Normal, true),
            (SnapshotKind::Live, true),
            (SnapshotKind::Sync, false),
            (SnapshotKind::Startup, false),
        ] {
            let wire = sample_threads_wire(kind, vec![thread.clone()]);
            let gui = wire.into_gui_event();
            let threads = match &gui {
                GuiEvent::ThreadsUpdated { threads, .. }
                | GuiEvent::LiveThreadsUpdated { threads, .. }
                | GuiEvent::SyncThreadsUpdated { threads, .. }
                | GuiEvent::StartupThreadsLoaded { threads, .. } => threads,
                _ => panic!("expected a threads event"),
            };
            assert_eq!(
                threads[0].messages[0].reaction_snapshot_fresh, stamped,
                "snapshot msg fresh for {kind:?}"
            );
            assert!(
                !threads[0].messages[1].reaction_snapshot_fresh,
                "plain msg never fresh for {kind:?}"
            );
        }
    }

    #[test]
    fn envelope_version_mismatch_is_unsupported_and_framing_survives() {
        let (mut a, mut b) = UnixStream::pair().expect("socket pair");
        let bad: Envelope<ServerMsg> = Envelope {
            v: PROTOCOL_V + 1,
            seq: 1,
            body: ServerMsg::Pong { nonce: 1 },
        };
        write_envelope(&mut a, &bad).expect("write bad-version frame");
        write_envelope(&mut a, &pong_envelope(2, 7)).expect("write good frame");

        let err = read_envelope::<ServerMsg>(&mut b)
            .expect_err("version mismatch must be rejected centrally");
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        // The error carries the frame length (number only), never payload.
        assert!(err.to_string().contains("bytes"), "error: {err}");

        let decoded: Envelope<ServerMsg> =
            read_envelope(&mut b).expect("frame after bad-version one decodes");
        assert!(matches!(decoded.body, ServerMsg::Pong { nonce: 7 }));
    }

    #[test]
    fn wire_cmd_debug_redacts_message_text() {
        let cmd = WireCmd::SendMessage {
            to_id: "t1".to_string(),
            text: "tin nhắn bí mật".to_string(),
            is_group: false,
        };
        let rendered = format!("{cmd:?}");
        assert_eq!(rendered, "SendMessage{..}");
        assert!(!rendered.contains("bí mật"));
        let client = ClientMsg::Cmd(cmd);
        assert!(!format!("{client:?}").contains("bí mật"));
    }

    #[test]
    fn probe_zero_timeout_does_not_hang_on_absent_socket() {
        if crate::ipc::daemon_endpoint().exists() {
            // A live socket would change the classification.
            return;
        }
        let start = std::time::Instant::now();
        let result = probe_daemon(Duration::ZERO, None, false);
        assert!(start.elapsed() < Duration::from_secs(5), "probe hung");
        assert_eq!(result, ProbeResult::Absent);
    }

    /// Legacy `SetCallDevices` frames without the toggle fields decode as off.
    #[test]
    fn set_call_devices_toggles_default_off_when_absent() {
        let legacy: WireCmd = serde_json::from_str(
            r#"{"type":"set_call_devices","mic":"m","camera":"c","speaker":"s","gain":100}"#,
        )
        .expect("legacy frame decodes");
        assert!(matches!(
            legacy,
            WireCmd::SetCallDevices {
                ns_enabled: false,
                adapt_enabled: false,
                ..
            }
        ));
    }
}
