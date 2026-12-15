//! Two-process IPC between the resident daemon and the GUI viewer (ADR 0005, M1).
//!
//! Framing is a `u32` little-endian length prefix followed by `serde_json`
//! bytes; one frame carries one [`Envelope`]. Transport is a Unix socket in
//! the data directory in M1. On non-Unix platforms [`connect`] always errors
//! so callers fall back to the standalone in-process path.

use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::chat::{ChatMessage, SeenEvent, Thread, TypingEvent};
use crate::gui::{GuiEvent, LocalHistoryRequest, WorkerCmd};

/// Wire protocol version spoken by this build.
pub const PROTOCOL_V: u32 = 1;
/// Maximum accepted frame payload size (32 MiB).
pub const MAX_FRAME_BYTES: u32 = 32 * 1024 * 1024;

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
/// [`WireCmd::SendMessage`] and [`WireCmd::SearchMessages`] are redacted, by
/// their manual `Debug` impl); log only the message tag and the frame length
/// instead (ADR 0005 D12).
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
        /// Client id of the failed bubble being retried; serde-defaulted so
        /// frames written before it existed still decode (protocol v1).
        #[serde(default)]
        client_message_id: Option<String>,
    },
    SendSeen {
        thread_id: String,
        last_msg_id: String,
        is_group: bool,
    },
    /// Search stored messages for `query`; `generation` is echoed back so the
    /// viewer can drop results for a query it has already replaced.
    SearchMessages {
        query: String,
        generation: u64,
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
}

impl std::fmt::Debug for WireCmd {
    /// Redacted `Debug`: `SendMessage` prints no fields and `SearchMessages`
    /// only its generation, so message text and the search query can never
    /// leak through a `{:?}` of a command (or of an enclosing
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
            WireCmd::SearchMessages { generation, .. } => f
                .debug_struct("SearchMessages")
                .field("generation", generation)
                .finish_non_exhaustive(),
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

/// One message-content search hit returned by the worker's SQLite scan.
///
/// Carries raw stored fields only: the GUI resolves the thread index, display
/// name and formatted time from its own live thread list when it applies the
/// result, so a hit for a thread that is no longer loaded is simply dropped.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
    pub thread_id: String,
    pub text: String,
    pub ts: i64,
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
        /// Stored outbox cli id of a recovered send; serde-defaulted so
        /// frames written before it existed still decode (protocol v1).
        #[serde(default)]
        client_message_id: Option<String>,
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
    /// Result of [`WireCmd::SearchMessages`], tagged with the generation the
    /// viewer sent so stale results are dropped on arrival.
    MessageSearchResults {
        generation: u64,
        hits: Vec<SearchHit>,
    },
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
                client_message_id,
            } => WireEvent::SendFailed {
                thread_id: thread_id.clone(),
                text: text.clone(),
                error: error.clone(),
                client_message_id: client_message_id.clone(),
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
            GuiEvent::MessageSearchResults { generation, hits } => {
                WireEvent::MessageSearchResults {
                    generation: *generation,
                    hits: hits.clone(),
                }
            }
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

    /// Owned counterpart of [`Self::from_gui_event`]: identical wire output,
    /// but the bulk payloads (thread lists, hydrated pages, friend/mute
    /// snapshots) are moved instead of cloned.
    ///
    /// The daemon bridge derives its snapshot-cache entry from the event by
    /// reference first, then hands the event over here, so the same thread
    /// payload is never copied into the cache and onto the wire queue. Small
    /// payloads keep the borrowing conversion below to avoid a second match
    /// arm for every scalar variant.
    pub fn from_gui_event_owned(ev: GuiEvent) -> Option<Self> {
        Some(match ev {
            GuiEvent::ThreadsUpdated {
                account,
                epoch,
                threads,
            } => WireEvent::Threads {
                kind: SnapshotKind::Normal,
                account,
                epoch,
                threads,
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
                account,
                epoch,
                threads,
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
                account,
                epoch,
                threads,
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
                account,
                epoch,
                threads,
                name,
                avatar,
                send2me_id,
                is_logged_in,
                expired,
            },
            GuiEvent::HistoryThreadsLoaded {
                threads,
                account_uin,
                epoch,
            } => WireEvent::HistoryThreadsLoaded {
                threads,
                account_uin,
                epoch,
            },
            GuiEvent::LocalHistoryLoaded { request, thread } => {
                WireEvent::LocalHistoryLoaded { request, thread }
            }
            GuiEvent::FriendsLoaded {
                account,
                epoch,
                ids,
            } => WireEvent::FriendsLoaded {
                account,
                epoch,
                ids: ids.into_iter().collect(),
            },
            GuiEvent::MuteSnapshotSynced {
                account,
                epoch,
                mute_map,
            } => WireEvent::MuteSnapshotSynced {
                account,
                epoch,
                mute_map,
            },
            GuiEvent::IncomingCall {
                call_id,
                caller_id,
                caller_name,
                is_video,
                is_group,
            } => WireEvent::IncomingCall {
                call_id,
                caller_id,
                caller_name,
                is_video,
                is_group,
            },
            GuiEvent::AttachmentSent { thread_id, msg } => {
                WireEvent::AttachmentSent { thread_id, msg }
            }
            GuiEvent::TypingEventsReceived(events) => WireEvent::TypingEventsReceived(events),
            GuiEvent::SeenEventsReceived(events) => WireEvent::SeenEventsReceived(events),
            GuiEvent::MessageSearchResults { generation, hits } => {
                WireEvent::MessageSearchResults { generation, hits }
            }
            other => return Self::from_gui_event(&other),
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
                client_message_id,
            } => GuiEvent::SendFailed {
                thread_id,
                text,
                error,
                client_message_id,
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
            WireEvent::MessageSearchResults { generation, hits } => {
                GuiEvent::MessageSearchResults { generation, hits }
            }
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
            | WireEvent::MessageSearchResults { .. }
            | WireEvent::StatusUpdate(_)
            | WireEvent::RefreshFinished { .. }
            | WireEvent::HistoryReachedStart { .. }
            | WireEvent::HistoryLoadFinished { .. }
            | WireEvent::HistoryStatusUpdate { .. }
            | WireEvent::IncomingCall { .. }
            | WireEvent::CallStateChanged(_)
            | WireEvent::CallRejected { .. } => None,
        }
    }
}

/// One cached thread entry for the daemon's attach snapshot: the thread shell
/// without message bodies.
///
/// The replay only feeds the viewer's sidebar and its identity/unread state;
/// the viewer hydrates message history from the local store when a thread
/// opens (`LocalHistoryLoaded`). Wrapping the shell keeps that invariant
/// structural: the inner thread is only ever built by [`Self::from_thread`],
/// which copies every field except `messages`, so a merge can never regrow
/// message bodies inside the cache.
#[derive(Clone, Debug, Default)]
pub(crate) struct ThreadSummary(Thread);

impl ThreadSummary {
    /// Derive the summary of `thread` by reference: every field is copied
    /// except the message list, the payload this cache exists to avoid
    /// retaining.
    pub(crate) fn from_thread(thread: &Thread) -> Self {
        Self(thread_shell(thread))
    }

    /// Expand back into the wire shell replayed on attach (empty messages).
    pub(crate) fn to_thread(&self) -> Thread {
        self.0.clone()
    }

    /// Fold a newer thread payload into this entry with the same field
    /// semantics as merging the full thread, without materialising its
    /// messages: the cached side merges by value in place, the incoming side
    /// is reduced to a shell first.
    ///
    /// The display pair `(preview, time)` follows one rule: an incoming
    /// thread older than this entry must not overwrite them. Snapshot replay
    /// and per-thread updates can arrive out of order, and `merge_thread_into`
    /// unions presentation flags instead of ordering by time, so the summary
    /// compares the presentation timestamps itself before the merge and keeps
    /// the cached pair when the incoming one is older. Within an accepted
    /// (not older) update, `preview` is replaced only when non-empty and
    /// `time` only when non-empty too: a metadata-only payload must not blank
    /// the cached label. A payload without a preview keeps both display
    /// fields, even if it carries a formatted time.
    pub(crate) fn merge(&mut self, incoming: &Thread) {
        let incoming_ts = crate::clock::normalize_ts_ms(incoming.presentation.last_message_ts);
        let cached_ts = crate::clock::normalize_ts_ms(self.0.presentation.last_message_ts);
        let not_older = incoming_ts >= cached_ts;
        let mut merged = std::mem::take(&mut self.0);
        crate::chat::merge_thread_into(&mut merged, thread_shell(incoming), true);
        if not_older && !incoming.preview.is_empty() {
            merged.preview = incoming.preview.clone();
            if !incoming.time.is_empty() {
                merged.time = incoming.time.clone();
            }
        }
        self.0 = merged;
    }

    pub(crate) fn id(&self) -> &str {
        &self.0.id
    }

    pub(crate) fn name(&self) -> &str {
        &self.0.name
    }

    pub(crate) fn is_group(&self) -> bool {
        self.0.is_group
    }

    pub(crate) fn vanish_enabled(&self) -> bool {
        self.0.vanish.as_ref().is_some_and(|v| v.enabled())
    }

    pub(crate) fn unread(&self) -> &crate::unread::UnreadState {
        &self.0.unread
    }
}

/// Copy a thread without its message bodies. Field-explicit on purpose: a new
/// `Thread` field fails compilation here until someone decides whether the
/// daemon cache needs it.
fn thread_shell(thread: &Thread) -> Thread {
    Thread {
        presentation: thread.presentation.clone(),
        id: thread.id.clone(),
        name: thread.name.clone(),
        preview: thread.preview.clone(),
        time: thread.time.clone(),
        avatar: thread.avatar.clone(),
        is_group: thread.is_group,
        messages: Vec::new(),
        unread: thread.unread.clone(),
        vanish: thread.vanish.clone(),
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
            client_message_id,
        } => WireCmd::SendMessage {
            to_id: to_id.clone(),
            text: text.clone(),
            is_group: *is_group,
            client_message_id: client_message_id.clone(),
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
        WorkerCmd::SearchMessages { query, generation } => WireCmd::SearchMessages {
            query: query.clone(),
            generation: *generation,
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
            client_message_id,
        } => WorkerCmd::SendMessage {
            to_id,
            text,
            is_group,
            client_message_id,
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
        WireCmd::SearchMessages { query, generation } => {
            WorkerCmd::SearchMessages { query, generation }
        }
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
                client_message_id: None,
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
                client_message_id: _,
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

        let worker_cmd = WorkerCmd::SendMessage {
            to_id: "t1".to_string(),
            text: "hi".to_string(),
            is_group: true,
            client_message_id: Some("4242".to_string()),
        };
        let wire_cmd = worker_cmd_to_wire(&worker_cmd).expect("SendMessage is allowlisted");
        let back = wire_cmd_to_worker(wire_cmd);
        assert!(
            matches!(back, WorkerCmd::SendMessage { ref to_id, ref text, is_group: true, client_message_id: Some(ref cli) } if to_id == "t1" && text == "hi" && cli == "4242"),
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

        // Search crosses the wire in both directions; its generation is what
        // lets the viewer drop an answer for a query it already replaced.
        let search_cmd = WorkerCmd::SearchMessages {
            query: "from:An has:image".to_string(),
            generation: 7,
        };
        let wire_search = worker_cmd_to_wire(&search_cmd).expect("SearchMessages is allowlisted");
        assert!(matches!(
            wire_search,
            WireCmd::SearchMessages { generation: 7, .. }
        ));
        assert!(matches!(
            wire_cmd_to_worker(wire_search),
            WorkerCmd::SearchMessages { ref query, generation: 7 } if query == "from:An has:image"
        ));
        let hits = vec![SearchHit {
            thread_id: "t1".to_string(),
            text: "xin chào".to_string(),
            ts: 9,
        }];
        let wire = WireEvent::from_gui_event(&GuiEvent::MessageSearchResults {
            generation: 3,
            hits: hits.clone(),
        })
        .expect("MessageSearchResults maps to wire");
        assert_eq!(wire.account_epoch(), None, "search results carry no epoch");
        match wire.into_gui_event() {
            GuiEvent::MessageSearchResults {
                generation,
                hits: back,
            } => {
                assert_eq!(generation, 3);
                assert_eq!(back, hits);
            }
            _ => panic!("expected MessageSearchResults"),
        }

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
                client_message_id: Some("c1".to_string()),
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
            WireEvent::MessageSearchResults {
                generation: 3,
                hits: vec![SearchHit {
                    thread_id: "t1".to_string(),
                    text: "chào".to_string(),
                    ts: 9,
                }],
            },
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
                client_message_id: None,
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
            WireCmd::SearchMessages {
                query: "from:An".to_string(),
                generation: 3,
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
        assert_eq!(events.len(), 27, "WireEvent variant count changed; extend this test");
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
            client_message_id: None,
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

    #[test]
    fn owned_conversion_matches_borrowing_conversion() {
        fn assert_parity(make: impl Fn() -> GuiEvent) {
            let borrowed = WireEvent::from_gui_event(&make());
            let owned = WireEvent::from_gui_event_owned(make());
            assert_eq!(
                serde_json::to_value(borrowed).expect("borrowed wire serializes"),
                serde_json::to_value(owned).expect("owned wire serializes"),
                "owned conversion must produce the same wire event",
            );
        }
        assert_parity(|| GuiEvent::ThreadsUpdated {
            account: "123".to_string(),
            epoch: 4,
            threads: vec![Thread {
                id: "t1".to_string(),
                messages: vec![ChatMessage::default()],
                ..Thread::default()
            }],
        });
        assert_parity(|| GuiEvent::StartupThreadsLoaded {
            account: "123".to_string(),
            epoch: 7,
            threads: vec![sample_thread("t1")],
            name: "An".to_string(),
            avatar: Some("a.png".to_string()),
            send2me_id: "s2m".to_string(),
            is_logged_in: true,
            expired: false,
        });
        assert_parity(|| GuiEvent::HistoryThreadsLoaded {
            threads: vec![sample_thread("t2")],
            account_uin: "123".to_string(),
            epoch: 4,
        });
        assert_parity(|| GuiEvent::LocalHistoryLoaded {
            request: LocalHistoryRequest::new("123", "t1", 4, 1),
            thread: Some(sample_thread("t1")),
        });
        assert_parity(|| GuiEvent::IncomingCall {
            call_id: 9,
            caller_id: "u1".to_string(),
            caller_name: "An".to_string(),
            is_video: true,
            is_group: false,
        });
        assert_parity(|| GuiEvent::MessageSent {
            client_message_id: "c1".to_string(),
            thread_id: "t1".to_string(),
            text: "hi".to_string(),
            msg_id: "m1".to_string(),
        });
        assert_parity(|| GuiEvent::MessageSearchResults {
            generation: 5,
            hits: vec![SearchHit {
                thread_id: "t1".to_string(),
                text: "hi".to_string(),
                ts: 3,
            }],
        });
        assert_parity(|| GuiEvent::QrFailed("boom".to_string()));
    }

    #[test]
    fn owned_conversion_moves_friend_ids_as_a_set() {
        let Some(WireEvent::FriendsLoaded { ids, .. }) =
            WireEvent::from_gui_event_owned(GuiEvent::FriendsLoaded {
                account: "123".to_string(),
                epoch: 4,
                ids: ["u1".to_string(), "u2".to_string()].into_iter().collect(),
            })
        else {
            panic!("FriendsLoaded maps to the wire");
        };
        let mut ids = ids;
        ids.sort();
        assert_eq!(ids, ["u1", "u2"]);
    }

    #[test]
    fn thread_summary_keeps_shell_fields_and_drops_messages() {
        let mut thread = Thread {
            id: "t1".to_string(),
            name: "An".to_string(),
            preview: "xin chào".to_string(),
            time: "10:00".to_string(),
            avatar: Some("a.png".to_string()),
            is_group: true,
            messages: vec![ChatMessage::default(), ChatMessage::default()],
            unread: crate::unread::UnreadState {
                last_seen_id: Some("9".to_string()),
                unread_ids: ["10".to_string()].into_iter().collect(),
                ..Default::default()
            },
            vanish: Some(crate::chat::VanishSetting {
                duration_sec: 60,
                started_at_sec: 1,
            }),
            ..Thread::default()
        };
        thread.presentation.pinned = true;
        thread.presentation.last_message_ts = 123;
        let summary = ThreadSummary::from_thread(&thread);
        let shell = summary.to_thread();
        assert!(shell.messages.is_empty(), "message bodies must not be cached");
        assert_eq!(shell.id, "t1");
        assert_eq!(shell.name, "An");
        assert_eq!(shell.preview, "xin chào");
        assert_eq!(shell.time, "10:00");
        assert_eq!(shell.avatar.as_deref(), Some("a.png"));
        assert!(shell.is_group);
        assert!(shell.presentation.pinned, "pinned stays on the shell");
        assert_eq!(shell.presentation.last_message_ts, 123);
        assert_eq!(shell.unread.last_seen_id.as_deref(), Some("9"));
        assert_eq!(summary.id(), "t1");
        assert_eq!(summary.name(), "An");
        assert!(summary.is_group());
        assert!(summary.vanish_enabled());
        assert_eq!(summary.unread().count(), 1);
    }

    #[test]
    fn thread_summary_merge_updates_fields_but_never_messages() {
        let mut summary = ThreadSummary::from_thread(&Thread {
            id: "t1".to_string(),
            ..Thread::default()
        });
        let incoming = Thread {
            id: "t1".to_string(),
            name: "Bình".to_string(),
            preview: "mới".to_string(),
            time: "11:00".to_string(),
            messages: vec![ChatMessage::default()],
            unread: crate::unread::UnreadState {
                last_seen_id: Some("7".to_string()),
                ..Default::default()
            },
            ..Thread::default()
        };
        summary.merge(&incoming);
        let shell = summary.to_thread();
        assert!(shell.messages.is_empty(), "merge must not regrow messages");
        assert_eq!(shell.name, "Bình");
        assert_eq!(shell.preview, "mới");
        assert_eq!(shell.time, "11:00");
        assert_eq!(shell.unread.last_seen_id.as_deref(), Some("7"));
    }

    #[test]
    fn thread_summary_merge_orders_display_pair_by_timestamp() {
        let mut cached = Thread {
            id: "t1".to_string(),
            preview: "cũ".to_string(),
            time: "10:00".to_string(),
            ..Thread::default()
        };
        cached.presentation.last_message_ts = 100;
        let mut summary = ThreadSummary::from_thread(&cached);

        // Same id, newer payload: the display pair follows.
        summary.merge(&Thread {
            id: "t1".to_string(),
            preview: "mới".to_string(),
            time: "11:00".to_string(),
            presentation: crate::chat::SidebarPresentation {
                last_message_ts: 200,
                ..Default::default()
            },
            ..Thread::default()
        });
        let shell = summary.to_thread();
        assert_eq!((shell.preview.as_str(), shell.time.as_str()), ("mới", "11:00"));

        // Metadata-only update (no preview): an empty preview must not blank
        // the cached one, even though it carries a formatted time.
        summary.merge(&Thread {
            id: "t1".to_string(),
            time: "12:00".to_string(),
            presentation: crate::chat::SidebarPresentation {
                last_message_ts: 300,
                ..Default::default()
            },
            unread: crate::unread::UnreadState {
                last_seen_id: Some("9".to_string()),
                ..Default::default()
            },
            ..Thread::default()
        });
        let shell = summary.to_thread();
        assert_eq!((shell.preview.as_str(), shell.time.as_str()), ("mới", "11:00"));
        assert_eq!(
            shell.unread.last_seen_id.as_deref(),
            Some("9"),
            "metadata still merges from a display-rejected payload"
        );

        // Newer preview with an empty time: the preview moves, the time stays.
        summary.merge(&Thread {
            id: "t1".to_string(),
            preview: "khác".to_string(),
            presentation: crate::chat::SidebarPresentation {
                last_message_ts: 300,
                ..Default::default()
            },
            ..Thread::default()
        });
        let shell = summary.to_thread();
        assert_eq!((shell.preview.as_str(), shell.time.as_str()), ("khác", "11:00"));

        // Out-of-order replay (older timestamp): the newer display pair wins.
        summary.merge(&Thread {
            id: "t1".to_string(),
            preview: "cũ hơn".to_string(),
            time: "09:00".to_string(),
            presentation: crate::chat::SidebarPresentation {
                last_message_ts: 50,
                ..Default::default()
            },
            ..Thread::default()
        });
        let shell = summary.to_thread();
        assert_eq!((shell.preview.as_str(), shell.time.as_str()), ("khác", "11:00"));
        assert!(shell.messages.is_empty());
    }
}
