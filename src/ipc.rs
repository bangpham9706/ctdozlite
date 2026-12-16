//! Two-process IPC between the resident daemon and the GUI viewer (ADR 0005, M1).
//!
//! Framing is a `u32` little-endian length prefix followed by `serde_json`
//! bytes; one frame carries one [`Envelope`]. Transport is a Unix socket in
//! the data directory in M1. On non-Unix platforms [`connect`] always errors
//! so callers fall back to the standalone in-process path.

use std::collections::{BTreeSet, HashMap};
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::chat::{ChatMessage, SeenEvent, Thread, TypingEvent};
use crate::store::ReminderItem;

/// Wire protocol version spoken by this build.
pub const PROTOCOL_V: u32 = 1;

/// Serde default for wire fields that are shown unless explicitly hidden.
fn default_true() -> bool {
    true
}
/// Maximum accepted frame payload size (32 MiB).
pub const MAX_FRAME_BYTES: u32 = 32 * 1024 * 1024;

/// Largest encoded call-video access unit carried over IPC (1 MiB, the ingress
/// assembly cap). Oversize units are dropped at this boundary, never truncated.
pub const MAX_CALL_AU_BYTES: usize = 1024 * 1024;

/// Worst-case base64 length of an access unit at [`MAX_CALL_AU_BYTES`].
pub const MAX_CALL_AU_B64_CHARS: usize = MAX_CALL_AU_BYTES.div_ceil(3) * 4;

/// Largest decoded RGBA payload one wire image event may carry (16 MiB):
/// the worker's 2048x2048 full-resolution decode cap times four channels.
/// Its base64 form stays under the 32 MiB frame cap.
pub const MAX_WIRE_IMAGE_RGBA_BYTES: usize = 16 * 1024 * 1024;

/// Worst-case base64 length of an image payload at [`MAX_WIRE_IMAGE_RGBA_BYTES`].
pub const MAX_WIRE_IMAGE_B64_CHARS: usize = MAX_WIRE_IMAGE_RGBA_BYTES.div_ceil(3) * 4;

/// Base64-encoded raw RGBA bytes whose `Debug` output never dumps pixels.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WireImageRgbaB64(pub String);

impl std::fmt::Debug for WireImageRgbaB64 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "WireImageRgbaB64(<{} b64 chars>)", self.0.len())
    }
}

/// One decoded image carried over IPC: dimensions plus raw RGBA bytes,
/// base64-encoded like [`WireEvent::CallVideoAu`] so a frame stays under
/// the frame cap (JSON never carries the pixels as a number array).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireDecodedImage {
    pub width: u32,
    pub height: u32,
    pub rgba_b64: WireImageRgbaB64,
}

/// One composer-queue file resolved daemon-side for
/// [`WireEvent::AttachmentsPrepared`]: the path the viewer queues verbatim,
/// the source pixel size, and the bounded thumbnail when the file decodes.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WirePreparedAttachment {
    pub path: PathBuf,
    /// Original `(width, height)` of the source image, kept for the tile hint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dims: Option<(u32, u32)>,
    /// Small preview decoded under the same caps as other wire images.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<WireDecodedImage>,
}

/// One path refused by the queue-time preflight, with the Vietnamese reason
/// the viewer toasts (the daemon records none of it itself).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WireRejectedAttachment {
    pub path: PathBuf,
    pub reason: String,
}

/// Encoded call AUs dropped at the IPC boundary (oversize or undecodable).
static CALL_AU_DROPPED: AtomicU64 = AtomicU64::new(0);

/// Encoded call AUs dropped at the IPC boundary so far.
pub fn call_au_dropped() -> u64 {
    CALL_AU_DROPPED.load(Ordering::Relaxed)
}

/// Records an access-unit drop without ever logging payload bytes.
pub(crate) fn record_call_au_drop(stream_key: &str, bytes: usize, reason: &str) {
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
    Event(Box<WireEvent>),
    ShowWindow,
    OpenThread {
        thread_id: String,
        /// True when the show came from a banner Reply action, so the GUI
        /// focuses the composer once the thread is selected.
        #[serde(default)]
        reply_focus: bool,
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

/// Client-side privacy-guard switches mirrored from the GUI to the daemon.
///
/// The `session` blocker statics are per process: in two-process mode the
/// daemon worker sends the outbound typing/delivered/seen traffic, so only
/// the daemon process's copies matter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrivacyBlockers {
    /// Block outbound typing indicators.
    pub typing: bool,
    /// Block outbound delivered receipts.
    pub delivered: bool,
    /// Block outbound seen receipts.
    pub seen: bool,
}

/// Proxy URL whose `Debug` output is redacted, so logging a payload that
/// carries it can never leak proxy credentials (ADR 0005 D12). Serializes as
/// the plain string; render user-visible text with
/// [`crate::session::redact_proxy_url`] too.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RedactedProxyUrl(pub String);

impl std::fmt::Debug for RedactedProxyUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&crate::session::redact_proxy_url(&self.0))
    }
}

/// Display mode for the floating notification bubble near the system tray.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrayBubbleMode {
    /// Rich corner chat bubble with sender name, message preview, and quick reply.
    #[default]
    Full,
    /// Compact single-line count notice ("Có n tin nhắn mới") without message content.
    Simple,
    /// Disable the tray notification bubble completely so it never overlaps other windows.
    Off,
}

impl TrayBubbleMode {
    /// Vietnamese option title shown in the Notifications settings panel.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Full => "Bong bóng chat đầy đủ",
            Self::Simple => "Thông báo đơn giản (Có n tin nhắn mới)",
            Self::Off => "Tắt bong bóng ở khay hệ thống",
        }
    }

    /// Vietnamese description explaining how the mode behaves.
    pub(crate) fn description(self) -> &'static str {
        match self {
            Self::Full => {
                "Hiển thị bong bóng xem trước người gửi, nội dung tin nhắn và trả lời nhanh"
            }
            Self::Simple => {
                "Chỉ hiển thị thông báo gọn nhẹ dạng \"Có n tin nhắn mới\", ẩn nội dung tin nhắn"
            }
            Self::Off => {
                "Không hiển thị bong bóng nổi ở khay hệ thống để tránh đè lên các màn hình khác"
            }
        }
    }
}

/// Daemon-owner preferences snapshot carried by
/// [`WireCmd::SyncDaemonPrefs`] (everything but its `epoch`).
///
/// Frozen field semantics:
/// - `hidden_threads`: banners show neither the thread name nor the message
///   text, use a generic body, keep the click tag, and still play sound. In
///   the GUI a thread counts as hidden while it is in this set and not
///   unlocked in the viewer session (no PIN gate); the daemon masks the
///   full synced set. The app-lock mask below still wins over both modes.
/// - `preview_hidden_threads`: the thread name may show, but the message
///   text is replaced by a generic line; `hidden_threads` wins when a thread
///   is in both sets. The GUI derives this set as its explicit
///   preview-hidden setting unioned with its hidden threads minus the
///   threads unlocked in the viewer session.
/// - `app_locked` with `hide_when_locked`: while both hold, every chat or
///   call banner is masked to a generic title/body regardless of the sets
///   above.
/// - `dnd_until`: Unix seconds; `0` means off, otherwise do-not-disturb is
///   active while `now < dnd_until` (no milliseconds, no other sentinel).
/// - `tray_bubble_mode`: mirrored for daemon-side consumers; `Simple`
///   collapses OS banners to a generic count body and `Off` sends no OS
///   banner (sound stays governed by `sound`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DaemonPrefs {
    pub enable_notifications: bool,
    pub sound: bool,
    pub tray_bubble_mode: TrayBubbleMode,
    /// Muted threads by id with their mute expiry (Unix seconds).
    pub muted_threads: HashMap<String, i64>,
    pub hidden_threads: BTreeSet<String>,
    pub preview_hidden_threads: BTreeSet<String>,
    pub privacy_blockers: PrivacyBlockers,
    pub app_locked: bool,
    pub hide_when_locked: bool,
    /// Unix seconds; `0` = off (active while `now < dnd_until`).
    pub dnd_until: u64,
}

impl DaemonPrefs {
    /// Wrap this snapshot as a [`WireCmd::SyncDaemonPrefs`] at `epoch`.
    pub fn to_wire_cmd(&self, epoch: u64) -> WireCmd {
        WireCmd::SyncDaemonPrefs {
            epoch,
            enable_notifications: self.enable_notifications,
            sound: self.sound,
            tray_bubble_mode: self.tray_bubble_mode,
            muted_threads: self.muted_threads.clone(),
            hidden_threads: self.hidden_threads.clone(),
            preview_hidden_threads: self.preview_hidden_threads.clone(),
            privacy_blockers: self.privacy_blockers,
            app_locked: self.app_locked,
            hide_when_locked: self.hide_when_locked,
            dnd_until: self.dnd_until,
        }
    }

    /// Whether do-not-disturb is active right now.
    pub fn dnd_active(&self) -> bool {
        self.dnd_until != 0 && crate::login::unix_now() < self.dnd_until.min(i64::MAX as u64) as i64
    }

    /// Whether banners, sounds and call rings may fire at all right now.
    pub fn notifications_active(&self) -> bool {
        self.enable_notifications && !self.dnd_active()
    }

    /// Whether banner content must be masked because the viewer is locked.
    pub fn masked_when_locked(&self) -> bool {
        self.app_locked && self.hide_when_locked
    }

    /// Apply the process-level effects: the privacy-blocker statics that
    /// every outbound typing/delivered/seen path in this process consults.
    pub fn apply_process_state(&self) {
        crate::session::set_privacy_blocker(
            self.privacy_blockers.typing,
            self.privacy_blockers.delivered,
            self.privacy_blockers.seen,
        );
    }
}

/// Legacy `SetCallDevices` frames carry no APM toggles; the on-by-default stages stay on.
fn call_apm_default_enabled() -> bool {
    true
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
    /// In-chat search over one thread's stored messages (daemon-side query).
    ///
    /// The terminal result comes back as [`WireEvent::ThreadSearchResults`].
    SearchThreadMessages {
        thread_id: String,
        query: String,
        request_id: u64,
    },
    LoadGroupHistory {
        group_id: String,
        is_group: bool,
        have: usize,
        user_initiated: bool,
    },
    LoadThreadMediaPage {
        thread_id: String,
        category: crate::store::ThreadMediaCategory,
        cursor: Option<String>,
        limit: usize,
        request_seq: u64,
    },
    SendMessage {
        to_id: String,
        text: String,
        is_group: bool,
        /// Optimistic bubble's client id; the daemon honors it verbatim as
        /// the wire `cliMsgId` when non-empty. Defaulted so a pre-carried-id
        /// GUI's frame still decodes (`PROTOCOL_V` stays 1); empty keeps the
        /// daemon's reservation-or-mint fallback. Also keys the outbox retry
        /// claim: the worker claims a failed row by this cli id when present,
        /// else by thread+text.
        #[serde(default)]
        client_message_id: String,
    },
    /// Send one tray GIF; `client_message_id` is serde-defaulted so frames
    /// from a GUI predating the carried id still decode (`PROTOCOL_V` 1).
    SendGif {
        to_id: String,
        gif: crate::chat::GifItem,
        is_group: bool,
        #[serde(default)]
        client_message_id: String,
    },
    /// Search GIFs by keyword; answered by [`WireEvent::GifSearchResults`].
    SearchGifs {
        keyword: String,
        #[serde(default)]
        offset: u32,
    },
    /// Fetch one trending GIF page; answered by
    /// [`WireEvent::GifTrendingLoaded`].
    FetchGifTrending {
        #[serde(default)]
        offset: u32,
    },
    /// Forward several messages to one target, one request per message.
    ///
    /// The frame carries every message, so a huge selection can approach
    /// the 32 MiB frame cap ([`MAX_FRAME_BYTES`]); the writer rejects an
    /// oversize frame instead of truncating it.
    ForwardMany {
        target_id: String,
        target_is_group: bool,
        msgs: Vec<ChatMessage>,
        target_name: String,
    },
    /// Read one thread's persisted draft daemon-side; answered by
    /// [`WireEvent::DraftRestored`].
    LoadDraft {
        uin: String,
        thread_id: String,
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
    SaveDraft {
        uin: String,
        thread_id: String,
        text: String,
        reply_ref: String,
    },
    /// Persist one message's starred state daemon-side; answered by
    /// [`WireEvent::MessageStarred`]. `uin`/`epoch` echo the toggle's
    /// account identity so the viewer can drop a stale completion.
    SetMessageStarred {
        uin: String,
        epoch: u64,
        thread_id: String,
        msg_id: String,
        starred: bool,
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
        /// Call id the GUI overlay is answering; empty means unverified (legacy peer).
        #[serde(default)]
        call_id: String,
    },
    EndCall,
    InviteGroupCallMembers {
        user_ids: Vec<String>,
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
        /// Acoustic echo cancellation toggle pushed from the GUI viewer (absent = on).
        #[serde(default = "call_apm_default_enabled")]
        aec_enabled: bool,
        /// Automatic gain control toggle pushed from the GUI viewer (absent = on).
        #[serde(default = "call_apm_default_enabled")]
        agc_enabled: bool,
    },
    CancelDownload {
        id: u64,
    },
    FetchDocPreview {
        msg_id: String,
        url: String,
        file_name: String,
    },
    ReadClipboardImage,
    /// Copy a photo itself to the daemon-side OS clipboard; answered by [`WireEvent::ImageCopiedToClipboard`].
    CopyImageToClipboard {
        request_id: u64,
        url: String,
    },
    /// Fetch and decode one sticker, avatar or thumbnail image daemon-side;
    /// answered by [`WireEvent::StickerImageReady`] or
    /// [`WireEvent::StickerImageFailed`].
    FetchStickerImage {
        key: String,
        url: String,
    },
    /// Decode one restored backup image daemon-side; answered by
    /// [`WireEvent::BackupImageFetched`]. The scope crosses as its account
    /// and generation only: the daemon rebuilds an unretired scope from
    /// them, and `is_current` still rejects it after an account switch.
    FetchBackupImage {
        account_id: String,
        generation: u64,
        key: String,
        media_id: String,
    },
    /// Fetch and stitch one cookieless map preview daemon-side; answered
    /// by [`WireEvent::MapImageReady`] or [`WireEvent::MapImageFailed`].
    FetchMapPreview {
        key: String,
        lat: f64,
        lon: f64,
        zoom: u8,
        width: u32,
        height: u32,
    },
    /// Read one legacy drawer media page daemon-side; answered by
    /// [`WireEvent::MediaPageLoaded`].
    LoadMediaPage {
        request_id: u64,
        thread_id: String,
        has: crate::store::SearchHas,
        before: Option<(i64, String)>,
        limit: usize,
    },
    /// Fetch one friend's social profile daemon-side; answered by
    /// [`WireEvent::SocialProfileLoaded`].
    FetchSocialProfile {
        target_uid: String,
    },
    /// Fetch one page of the logged-in account's own social avatars
    /// daemon-side; answered by [`WireEvent::SocialAvatarsLoaded`].
    FetchMySocialAvatars {
        page: u32,
        count: u32,
    },
    /// Fetch the home timeline feed daemon-side; answered by
    /// [`WireEvent::SocialTimelineLoaded`].
    FetchTimelineFeed {
        friend_uids: Vec<String>,
        shared_media_by_uid: HashMap<String, Vec<crate::feed::FeedMedia>>,
    },
    /// Stop the daemon-side attachment upload queue at the next chunk/file boundary.
    CancelUploads,
    /// Resolve picked/dropped/pasted paths into composer queue items
    /// daemon-side (queue-time preflight plus bounded thumbnail decode);
    /// answered by [`WireEvent::AttachmentsPrepared`]. Paths cross verbatim
    /// because the daemon runs on the same machine and user as the viewer.
    PrepareAttachments {
        paths: Vec<PathBuf>,
    },
    /// Upload and send queued attachments; the daemon owns the session, so
    /// it performs the upload. Progress and terminal outcomes arrive as
    /// `StatusUpdate` / `UploadProgress` / `AttachmentSent` / `SendFailed`
    /// (and `MessageSent` for a caption without photos), mirroring the
    /// in-process worker.
    SendAttachments {
        to_id: String,
        is_group: bool,
        items: Vec<crate::chat::SendAttachmentItem>,
        #[serde(default)]
        caption: String,
        #[serde(default)]
        original_hd: bool,
    },
    /// Fetch one group poll (`/api/poll/detail`); answered by [`WireEvent::PollDetailLoaded`].
    FetchPoll {
        poll_id: String,
    },
    /// Submit the full new selection for a poll, then re-read it; answered by
    /// [`WireEvent::PollVoted`], followed by [`WireEvent::PollDetailLoaded`]
    /// when the vote succeeded.
    VotePoll {
        poll_id: String,
        option_ids: Vec<i64>,
    },
    /// Create a poll in a group thread; answered by [`WireEvent::PollCreated`].
    CreatePoll {
        thread_id: String,
        draft: crate::poll::PollCreateDraft,
    },
    /// Share a poll to the group board; answered by [`WireEvent::PollShared`].
    SharePoll {
        poll_id: String,
    },
    /// Close a poll the user created; answered by [`WireEvent::PollLocked`],
    /// followed by [`WireEvent::PollDetailLoaded`] when the close succeeded.
    LockPoll {
        poll_id: String,
    },
    /// Add one option to a poll; answered by [`WireEvent::PollOptionAdded`],
    /// followed by [`WireEvent::PollDetailLoaded`] when the add succeeded.
    AddPollOption {
        poll_id: String,
        content: String,
        voted_option_ids: Vec<i64>,
    },
    /// Replace the daemon-owner preferences wholesale (notifications, mutes,
    /// hidden/preview-hidden threads, privacy blockers, lock masking, DND).
    ///
    /// `epoch` is monotonic per GUI sender: the daemon drops syncs below the
    /// last applied epoch, treats an exact repeat as an idempotent no-op, and
    /// always accepts the first sync after an attach (its epoch floor resets
    /// on attach, so a fresh viewer's epoch `0` or `1` is never locked out).
    ///
    /// Consumed by the daemon IPC bridge, never forwarded to the worker: the
    /// running notifier and the process privacy statics are bridge-side.
    SyncDaemonPrefs {
        epoch: u64,
        enable_notifications: bool,
        sound: bool,
        tray_bubble_mode: TrayBubbleMode,
        muted_threads: HashMap<String, i64>,
        hidden_threads: BTreeSet<String>,
        preview_hidden_threads: BTreeSet<String>,
        privacy_blockers: PrivacyBlockers,
        app_locked: bool,
        hide_when_locked: bool,
        /// Unix seconds; `0` = off (active while `now < dnd_until`).
        dnd_until: u64,
    },
    /// Apply (or clear, when empty) the outbound proxy in the daemon worker
    /// session.
    ///
    /// The raw URL crosses only the `0600` daemon socket and must never be
    /// logged: any rendering uses [`crate::session::redact_proxy_url`].
    SetProxy {
        proxy_url: String,
    },
    /// Ask the daemon worker for a fresh QR login code; answered by
    /// [`WireEvent::QrReady`], followed by [`WireEvent::QrScanned`] and the
    /// usual login terminal events, or by [`WireEvent::QrFailed`].
    RequestQr,
    /// Password login against the daemon session; answered by
    /// [`WireEvent::LoginSuccess`] or [`WireEvent::LoginFailed`].
    ///
    /// The password crosses only the `0600` daemon socket and must never be
    /// logged: the manual `Debug` below prints no fields at all.
    LoginPassword {
        phone: String,
        pass: String,
    },
    /// Edit one outgoing message (recall the old one, then send the new
    /// text); answered by [`WireEvent::MessageEdited`] on success or
    /// [`WireEvent::SendFailed`] when the send leg fails.
    EditMessageCommit {
        to_id: String,
        is_group: bool,
        old_msg: ChatMessage,
        new_text: String,
    },
    /// Save a photo or video into the configured download directory;
    /// answered by [`WireEvent::MediaSaved`].
    ///
    /// `backup_account`/`backup_generation` rebuild the daemon-side
    /// backup-media scope (the GUI scope object itself cannot cross the
    /// wire); both are serde-defaulted so older frames still decode.
    SaveMedia {
        url: String,
        file_name: String,
        download_dir: String,
        #[serde(default)]
        cached_path: Option<PathBuf>,
        #[serde(default)]
        backup_account: String,
        #[serde(default)]
        backup_generation: u64,
    },
    /// React to one message; answered by [`WireEvent::Reacted`] on success
    /// or a `StatusUpdate` failure event from the worker.
    React {
        to_id: String,
        is_group: bool,
        msg: ChatMessage,
        reaction: String,
    },
    /// Delete one message for the local account only; answered by
    /// [`WireEvent::MessageDeleted`] on success or a `StatusUpdate`
    /// failure event from the worker.
    DeleteForMe {
        to_id: String,
        is_group: bool,
        msg: ChatMessage,
    },
    /// Recall one message for everyone; answered by
    /// [`WireEvent::MessageRecalled`] on success or a `StatusUpdate`
    /// failure event from the worker.
    RecallMessage {
        to_id: String,
        is_group: bool,
        msg: ChatMessage,
    },
    /// Send one sticker; answered by [`WireEvent::StickerSent`] on
    /// success or [`WireEvent::SendFailed`] on failure.
    SendSticker {
        to_id: String,
        sticker_id: u64,
        cate_id: u64,
        sticker_type: u32,
        is_group: bool,
    },
    /// Search stickers by keyword; answered by
    /// [`WireEvent::StickerSearchResults`].
    SearchStickers {
        keyword: String,
    },
    /// Pin or unpin one message on the group board; answered by
    /// [`WireEvent::MessagePinResult`].
    PinMessage {
        thread_id: String,
        is_group: bool,
        msg: ChatMessage,
        pin: bool,
        topic_id: String,
    },
    /// Download one file into a directory; answered by
    /// [`WireEvent::FileDownloaded`] plus download progress and finish
    /// events from the daemon-side download registry.
    ///
    /// `backup_account`/`backup_generation` rebuild the daemon-side
    /// backup-media scope like [`WireCmd::SaveMedia`]; both are
    /// serde-defaulted so older frames still decode.
    DownloadFile {
        url: String,
        file_name: String,
        download_dir: String,
        #[serde(default)]
        backup_account: String,
        #[serde(default)]
        backup_generation: u64,
    },
    /// Translate one message daemon-side; answered by
    /// [`WireEvent::MessageTranslated`]. The message text crosses only
    /// the `0600` daemon socket and must never be logged: the manual
    /// `Debug` below omits it, like [`WireCmd::SendMessage`].
    TranslateMessage {
        thread_id: String,
        msg_id: String,
        text: String,
        target_lang: String,
        source_lang: String,
        generation: u64,
    },
    /// Look up a Zalo profile by phone number daemon-side; answered by
    /// [`WireEvent::PhoneLookupSuccess`] or [`WireEvent::PhoneLookupFailed`].
    ///
    /// The phone number is personal data: it crosses only the `0600`
    /// daemon socket and the manual `Debug` below prints no fields.
    LookupPhone {
        phone: String,
    },
    /// Fetch the sticker store pack list daemon-side; answered by
    /// [`WireEvent::StickerStoreLoaded`].
    FetchStickerStore,
    /// Fetch one sticker pack's items daemon-side; answered by
    /// [`WireEvent::StickerPackItemsLoaded`].
    FetchStickerPack {
        cate_id: u64,
        name: String,
    },
    /// Fetch and parse one ZInstant PC HTML OA card daemon-side block;
    /// answered by [`WireEvent::ZInstantCardLoaded`] on success or
    /// [`WireEvent::StickerImageFailed`] with the `zinst_` key on failure.
    FetchZInstantCard {
        msg_id: String,
        url: String,
        base_card: crate::chat::OaRichCard,
    },
    /// Mute or unmute one conversation on the server
    /// (`/api/social/profile/setmute`); answered by
    /// [`WireEvent::MuteSnapshotSynced`] on success (the reconciled mute
    /// snapshot) or a `StatusUpdate` failure event from the worker.
    MuteThread {
        thread_id: String,
        is_group: bool,
        duration_sec: i64,
        mute: bool,
    },
    /// Toggle `archivedChatStatus` (`split_priority_inbox`) via
    /// `/api/setting/update`; answered by
    /// [`WireEvent::ArchivedChatStatusUpdated`].
    SetSplitPriorityInbox {
        uin: String,
        activation_gen: u64,
        enabled: bool,
        previous: bool,
        op_seq: u64,
    },
    /// Move a conversation between "Ưu tiên" and "Khác" via
    /// `/api/archivedchat/update`; answered by
    /// [`WireEvent::ArchivedThreadUpdated`].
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
    /// Turn the local-only auto-delete timer on or off for one thread
    /// (`duration_sec <= 0` = off); answered by
    /// [`WireEvent::VanishSettingChanged`].
    SetThreadVanish {
        thread_id: String,
        duration_sec: i64,
    },
    /// Delete the conversation history for the local account on the server;
    /// answered by [`WireEvent::ThreadDeleted`].
    ///
    /// The viewer must not remove its local thread rows before this command
    /// is acknowledged: a drop or server rejection has to leave the thread
    /// intact (apply-on-ack).
    DeleteThread {
        thread_id: String,
        is_group: bool,
        last_cli_msg_id: String,
    },
    /// Leave a Zalo group (endpoint `/api/group/leave`, cmd 11189); answered
    /// by [`WireEvent::GroupLeft`].
    ///
    /// Like [`WireCmd::DeleteThread`], the viewer defers its local thread
    /// removal until the ack: a failed leave keeps the group.
    LeaveGroup {
        uin: String,
        activation_gen: u64,
        group_id: String,
        silent: bool,
    },
    /// Switch the daemon-owned session to one saved account snapshot
    /// (`accounts/<target_uin>.json`), executing the file swap in the daemon
    /// (the single owner of `session.json`).
    ///
    /// Answered by a fresh startup snapshot for the new account (the viewer
    /// rebuilds identity and threads through its normal snapshot path) or by
    /// [`WireEvent::AccountSwitchFailed`]. A switch to a session the server
    /// already refused still succeeds here and is followed by
    /// [`WireEvent::SessionExpired`], so the viewer lands on the QR login
    /// with an explicit message instead of pretending to be online.
    SwitchAccount {
        target_uin: String,
    },
    /// Send a typing indicator for one conversation. Fire-and-forget: the
    /// worker reports nothing back, so there is no answer event.
    SendTyping {
        thread_id: String,
        is_group: bool,
    },
    /// Upload and send one recorded voice message. The daemon shares the
    /// viewer's filesystem, so `voice_path` (and its owner-only
    /// `voice_dir`) name the same files; the worker deletes both once the
    /// send settles. Answered by [`WireEvent::AttachmentSent`] or
    /// [`WireEvent::SendFailed`].
    SendVoice {
        to_id: String,
        is_group: bool,
        voice_path: String,
        voice_dir: Option<String>,
        mime: String,
        duration_secs: u64,
    },
    /// Send a reply quoting one message; answered by
    /// [`WireEvent::QuoteSent`] or [`WireEvent::SendFailed`].
    ///
    /// The text and the quoted message cross only the `0600` daemon socket;
    /// the manual `Debug` below omits them.
    SendQuote {
        to_id: String,
        text: String,
        quoted: ChatMessage,
        is_group: bool,
        /// Same carried-id contract as [`WireCmd::SendMessage`].
        #[serde(default)]
        client_message_id: String,
    },
    /// Send one native contact card; answered by
    /// [`WireEvent::ContactCardSent`] or [`WireEvent::SendFailed`].
    SendContactCard {
        to_id: String,
        contact_uid: String,
        contact_name: String,
        is_group: bool,
    },
    /// Fetch one group's member list daemon-side; answered by
    /// [`WireEvent::GroupMembersLoaded`].
    FetchGroupMembers {
        group_id: String,
    },
    /// Read one user's friendship status; answered by
    /// [`WireEvent::FriendStatusChecked`] (a failed lookup answers a
    /// `Toast` instead).
    CheckFriendStatus {
        user_id: String,
    },
    /// Send a friend request; the daemon reports through `Toast` /
    /// `StatusUpdate` plus [`WireEvent::FriendStatusChecked`].
    AddFriend {
        user_id: String,
        user_name: String,
    },
    /// Accept an incoming friend request; like [`WireCmd::AddFriend`].
    AcceptFriend {
        user_id: String,
        user_name: String,
    },
    /// Reject an incoming friend request; like [`WireCmd::AddFriend`].
    RejectFriend {
        user_id: String,
        user_name: String,
    },
    /// Undo an outgoing friend request; like [`WireCmd::AddFriend`].
    UndoFriend {
        user_id: String,
        user_name: String,
    },
    /// Reload the pinned board items of one conversation daemon-side;
    /// answered by [`WireEvent::BoardPinsUpdated`].
    RefreshBoardPins {
        thread_id: String,
        is_group: bool,
    },
    /// Parse one link's preview metadata daemon-side; answered by
    /// [`WireEvent::LinkPreviewReady`].
    ParseLinkPreview {
        url: String,
    },
    /// Ask for composer sticker suggestions of one keyword daemon-side;
    /// answered by [`WireEvent::ComposerStickerSuggestions`].
    SuggestComposerStickers {
        keyword: String,
    },
    /// Fetch one video's thumbnail daemon-side; answered by
    /// [`WireEvent::StickerImageReady`] or [`WireEvent::StickerImageFailed`]
    /// keyed by `key`.
    FetchVideoThumbnail {
        key: String,
        url: String,
    },
}

impl WireCmd {
    /// The `(epoch, prefs)` carried by a [`WireCmd::SyncDaemonPrefs`], if any.
    pub fn sync_daemon_prefs(&self) -> Option<(u64, DaemonPrefs)> {
        match self {
            WireCmd::SyncDaemonPrefs {
                epoch,
                enable_notifications,
                sound,
                tray_bubble_mode,
                muted_threads,
                hidden_threads,
                preview_hidden_threads,
                privacy_blockers,
                app_locked,
                hide_when_locked,
                dnd_until,
            } => Some((
                *epoch,
                DaemonPrefs {
                    enable_notifications: *enable_notifications,
                    sound: *sound,
                    tray_bubble_mode: *tray_bubble_mode,
                    muted_threads: muted_threads.clone(),
                    hidden_threads: hidden_threads.clone(),
                    preview_hidden_threads: preview_hidden_threads.clone(),
                    privacy_blockers: *privacy_blockers,
                    app_locked: *app_locked,
                    hide_when_locked: *hide_when_locked,
                    dnd_until: *dnd_until,
                },
            )),
            _ => None,
        }
    }
}

/// Request token tying an in-flight local SQLite page load to the selected account, conversation, and epoch.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LocalHistoryRequest {
    account: String,
    thread_id: String,
    epoch: u64,
    sequence: u64,
}

impl LocalHistoryRequest {
    pub fn new(account: &str, thread_id: &str, epoch: u64, sequence: u64) -> Self {
        Self {
            account: account.into(),
            thread_id: thread_id.into(),
            epoch,
            sequence,
        }
    }

    pub fn is_current(
        &self,
        pending: Option<&Self>,
        account: &str,
        thread_id: &str,
        epoch: u64,
    ) -> bool {
        pending == Some(self) && self.targets(account, thread_id, epoch)
    }

    pub(crate) fn targets(&self, account: &str, thread_id: &str, epoch: u64) -> bool {
        self.account == account && self.thread_id == thread_id && self.epoch == epoch
    }

    pub(super) fn account(&self) -> &str {
        &self.account
    }

    pub(super) fn thread_id(&self) -> &str {
        &self.thread_id
    }

    pub(super) fn epoch(&self) -> u64 {
        self.epoch
    }
}

impl ServerMsg {
    /// The wire event this frame carries, if any.
    pub(crate) fn event(&self) -> Option<&WireEvent> {
        match self {
            ServerMsg::Event(event) => Some(event),
            _ => None,
        }
    }

    /// Mutable counterpart of [`Self::event`].
    pub(crate) fn event_mut(&mut self) -> Option<&mut WireEvent> {
        match self {
            ServerMsg::Event(event) => Some(event),
            _ => None,
        }
    }
}

impl std::fmt::Debug for WireCmd {
    /// Redacted `Debug`: `SendMessage` prints no fields and `SearchMessages`
    /// only its generation, so message text and the search query can never
    /// leak through a `{:?}` of a command (or of an enclosing
    /// `ClientMsg`/`Envelope<ClientMsg>`). `PrepareAttachments` and
    /// `SendAttachments` likewise print only counts, never file paths or the
    /// caption.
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
            WireCmd::SearchThreadMessages {
                thread_id,
                query: _,
                request_id,
            } => f
                .debug_struct("SearchThreadMessages")
                .field("thread_id", thread_id)
                .field("request_id", request_id)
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
            WireCmd::LoadThreadMediaPage {
                thread_id,
                category,
                cursor,
                limit,
                request_seq,
            } => f
                .debug_struct("LoadThreadMediaPage")
                .field("thread_id", thread_id)
                .field("category", category)
                .field("cursor", cursor)
                .field("limit", limit)
                .field("request_seq", request_seq)
                .finish(),
            WireCmd::SendMessage { .. } => write!(f, "SendMessage{{..}}"),
            WireCmd::SendGif { to_id, .. } => f
                .debug_struct("SendGif")
                .field("to_id", to_id)
                .finish_non_exhaustive(),
            WireCmd::SearchGifs { offset, .. } => f
                .debug_struct("SearchGifs")
                .field("offset", offset)
                .finish_non_exhaustive(),
            WireCmd::FetchGifTrending { offset } => f
                .debug_struct("FetchGifTrending")
                .field("offset", offset)
                .finish(),
            WireCmd::SearchMessages { generation, .. } => f
                .debug_struct("SearchMessages")
                .field("generation", generation)
                .finish_non_exhaustive(),
            WireCmd::ForwardMany {
                target_id,
                target_is_group,
                msgs,
                target_name,
            } => f
                .debug_struct("ForwardMany")
                .field("target_id", target_id)
                .field("target_is_group", target_is_group)
                .field("count", &msgs.len())
                .field("target_name", target_name)
                .finish(),
            WireCmd::LoadDraft { uin, thread_id } => f
                .debug_struct("LoadDraft")
                .field("uin", uin)
                .field("thread_id", thread_id)
                .finish(),
            WireCmd::SetMessageStarred {
                uin,
                epoch,
                thread_id,
                msg_id,
                starred,
            } => f
                .debug_struct("SetMessageStarred")
                .field("uin", uin)
                .field("epoch", epoch)
                .field("thread_id", thread_id)
                .field("msg_id", msg_id)
                .field("starred", starred)
                .finish(),
            WireCmd::SaveDraft { thread_id, .. } => f
                .debug_struct("SaveDraft")
                .field("thread_id", thread_id)
                .finish(),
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
                call_id,
            } => f
                .debug_struct("AnswerCall")
                .field("accept", accept)
                .field("cam_start_off", cam_start_off)
                .field("call_id", call_id)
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
            WireCmd::HoldCall { hold } => f
                .debug_struct("HoldCall")
                .field("hold", hold)
                .finish(),
            WireCmd::SetCallDevices {
                mic,
                camera,
                speaker,
                gain,
                ns_enabled,
                adapt_enabled,
                aec_enabled,
                agc_enabled,
            } => f
                .debug_struct("SetCallDevices")
                .field("mic", mic)
                .field("camera", camera)
                .field("speaker", speaker)
                .field("gain", gain)
                .field("ns_enabled", ns_enabled)
                .field("adapt_enabled", adapt_enabled)
                .field("aec_enabled", aec_enabled)
                .field("agc_enabled", agc_enabled)
                .finish(),
            WireCmd::CancelDownload { id } => f
                .debug_struct("CancelDownload")
                .field("id", id)
                .finish(),
            WireCmd::FetchDocPreview {
                msg_id,
                file_name,
                ..
            } => f
                .debug_struct("FetchDocPreview")
                .field("msg_id", msg_id)
                .field("url", &"..")
                .field("file_name", file_name)
                .finish(),
            WireCmd::ReadClipboardImage => write!(f, "ReadClipboardImage"),
            WireCmd::CopyImageToClipboard { request_id, .. } => f
                .debug_struct("CopyImageToClipboard")
                .field("request_id", request_id)
                .field("url", &"..")
                .finish(),
            WireCmd::FetchStickerImage { key, .. } => f
                .debug_struct("FetchStickerImage")
                .field("key", key)
                .field("url", &"..")
                .finish(),
            WireCmd::FetchBackupImage {
                account_id,
                generation,
                key,
                ..
            } => f
                .debug_struct("FetchBackupImage")
                .field("account_id", account_id)
                .field("generation", generation)
                .field("key", key)
                .field("media_id", &"..")
                .finish(),
            WireCmd::FetchMapPreview {
                key,
                lat,
                lon,
                zoom,
                width,
                height,
            } => f
                .debug_struct("FetchMapPreview")
                .field("key", key)
                .field("lat", lat)
                .field("lon", lon)
                .field("zoom", zoom)
                .field("width", width)
                .field("height", height)
                .finish(),
            WireCmd::LoadMediaPage {
                request_id,
                thread_id,
                has,
                before,
                limit,
            } => f
                .debug_struct("LoadMediaPage")
                .field("request_id", request_id)
                .field("thread_id", thread_id)
                .field("has", has)
                .field("before", before)
                .field("limit", limit)
                .finish(),
            WireCmd::FetchSocialProfile { target_uid } => f
                .debug_struct("FetchSocialProfile")
                .field("target_uid", target_uid)
                .finish(),
            WireCmd::FetchMySocialAvatars { page, count } => f
                .debug_struct("FetchMySocialAvatars")
                .field("page", page)
                .field("count", count)
                .finish(),
            WireCmd::FetchTimelineFeed {
                friend_uids,
                shared_media_by_uid,
            } => f
                .debug_struct("FetchTimelineFeed")
                .field("friends", &friend_uids.len())
                .field("shared_media", &shared_media_by_uid.len())
                .finish(),
            WireCmd::CancelUploads => write!(f, "CancelUploads"),
            WireCmd::PrepareAttachments { paths } => f
                .debug_struct("PrepareAttachments")
                .field("count", &paths.len())
                .finish(),
            WireCmd::SendAttachments {
                to_id,
                is_group,
                items,
                ..
            } => f
                .debug_struct("SendAttachments")
                .field("to_id", to_id)
                .field("is_group", is_group)
                .field("count", &items.len())
                .finish_non_exhaustive(),
            WireCmd::FetchPoll { poll_id } => f
                .debug_struct("FetchPoll")
                .field("poll_id", poll_id)
                .finish(),
            WireCmd::VotePoll { poll_id, .. } => f
                .debug_struct("VotePoll")
                .field("poll_id", poll_id)
                .finish_non_exhaustive(),
            WireCmd::CreatePoll { thread_id, .. } => f
                .debug_struct("CreatePoll")
                .field("thread_id", thread_id)
                .finish_non_exhaustive(),
            WireCmd::SharePoll { poll_id } => f
                .debug_struct("SharePoll")
                .field("poll_id", poll_id)
                .finish(),
            WireCmd::LockPoll { poll_id } => f
                .debug_struct("LockPoll")
                .field("poll_id", poll_id)
                .finish(),
            WireCmd::AddPollOption { poll_id, .. } => f
                .debug_struct("AddPollOption")
                .field("poll_id", poll_id)
                .finish_non_exhaustive(),
            WireCmd::SyncDaemonPrefs {
                epoch,
                enable_notifications,
                app_locked,
                dnd_until,
                muted_threads,
                hidden_threads,
                preview_hidden_threads,
                ..
            } => f
                .debug_struct("SyncDaemonPrefs")
                .field("epoch", epoch)
                .field("enable_notifications", enable_notifications)
                .field("app_locked", app_locked)
                .field("dnd_until", dnd_until)
                .field("muted", &muted_threads.len())
                .field("hidden", &hidden_threads.len())
                .field("preview_hidden", &preview_hidden_threads.len())
                .finish_non_exhaustive(),
            WireCmd::SetProxy { .. } => write!(f, "SetProxy{{..}}"),
            WireCmd::SwitchAccount { target_uin } => f
                .debug_struct("SwitchAccount")
                .field("target_uin", target_uin)
                .finish(),
            WireCmd::RequestQr => write!(f, "RequestQr"),
            WireCmd::LoginPassword { .. } => write!(f, "LoginPassword{{..}}"),
            WireCmd::EditMessageCommit {
                to_id,
                is_group,
                old_msg,
                ..
            } => f
                .debug_struct("EditMessageCommit")
                .field("to_id", to_id)
                .field("is_group", is_group)
                .field("old_msg_id", &old_msg.id)
                .finish_non_exhaustive(),
            WireCmd::SaveMedia {
                file_name,
                cached_path,
                ..
            } => f
                .debug_struct("SaveMedia")
                .field("url", &"..")
                .field("file_name", file_name)
                .field("cached_path_present", &cached_path.is_some())
                .finish_non_exhaustive(),
            WireCmd::React {
                to_id,
                is_group,
                msg,
                ..
            } => f
                .debug_struct("React")
                .field("to_id", to_id)
                .field("is_group", is_group)
                .field("msg_id", &msg.id)
                .finish_non_exhaustive(),
            WireCmd::DeleteForMe {
                to_id,
                is_group,
                msg,
            } => f
                .debug_struct("DeleteForMe")
                .field("to_id", to_id)
                .field("is_group", is_group)
                .field("msg_id", &msg.id)
                .finish(),
            WireCmd::RecallMessage {
                to_id,
                is_group,
                msg,
            } => f
                .debug_struct("RecallMessage")
                .field("to_id", to_id)
                .field("is_group", is_group)
                .field("msg_id", &msg.id)
                .finish(),
            WireCmd::SendSticker {
                to_id,
                sticker_id,
                cate_id,
                sticker_type,
                is_group,
            } => f
                .debug_struct("SendSticker")
                .field("to_id", to_id)
                .field("sticker_id", sticker_id)
                .field("cate_id", cate_id)
                .field("sticker_type", sticker_type)
                .field("is_group", is_group)
                .finish(),
            WireCmd::SearchStickers { .. } => write!(f, "SearchStickers{{..}}"),
            WireCmd::PinMessage {
                thread_id,
                is_group,
                msg,
                pin,
                topic_id,
            } => f
                .debug_struct("PinMessage")
                .field("thread_id", thread_id)
                .field("is_group", is_group)
                .field("msg_id", &msg.id)
                .field("pin", pin)
                .field("topic_id", topic_id)
                .finish(),
            WireCmd::DownloadFile { file_name, .. } => f
                .debug_struct("DownloadFile")
                .field("url", &"..")
                .field("file_name", file_name)
                .finish_non_exhaustive(),
            WireCmd::MuteThread {
                thread_id,
                is_group,
                duration_sec,
                mute,
            } => f
                .debug_struct("MuteThread")
                .field("thread_id", thread_id)
                .field("is_group", is_group)
                .field("duration_sec", duration_sec)
                .field("mute", mute)
                .finish(),
            WireCmd::SetSplitPriorityInbox {
                enabled, op_seq, ..
            } => f
                .debug_struct("SetSplitPriorityInbox")
                .field("enabled", enabled)
                .field("op_seq", op_seq)
                .finish_non_exhaustive(),
            WireCmd::UpdateArchivedThread {
                thread_id,
                is_group,
                archive,
                op_seq,
                ..
            } => f
                .debug_struct("UpdateArchivedThread")
                .field("thread_id", thread_id)
                .field("is_group", is_group)
                .field("archive", archive)
                .field("op_seq", op_seq)
                .finish_non_exhaustive(),
            WireCmd::SetThreadVanish {
                thread_id,
                duration_sec,
            } => f
                .debug_struct("SetThreadVanish")
                .field("thread_id", thread_id)
                .field("duration_sec", duration_sec)
                .finish(),
            WireCmd::DeleteThread {
                thread_id,
                is_group,
                ..
            } => f
                .debug_struct("DeleteThread")
                .field("thread_id", thread_id)
                .field("is_group", is_group)
                .finish_non_exhaustive(),
            WireCmd::LeaveGroup {
                group_id, silent, ..
            } => f
                .debug_struct("LeaveGroup")
                .field("group_id", group_id)
                .field("silent", silent)
                .finish_non_exhaustive(),
            WireCmd::SetCallScreenShare { .. } => write!(f, "SetCallScreenShare{{..}}"),
            WireCmd::TranslateMessage {
                thread_id,
                msg_id,
                generation,
                ..
            } => f
                .debug_struct("TranslateMessage")
                .field("thread_id", thread_id)
                .field("msg_id", msg_id)
                .field("generation", generation)
                .finish_non_exhaustive(),
            WireCmd::LookupPhone { .. } => write!(f, "LookupPhone{{..}}"),
            WireCmd::FetchStickerStore => write!(f, "FetchStickerStore"),
            WireCmd::FetchStickerPack { cate_id, name } => f
                .debug_struct("FetchStickerPack")
                .field("cate_id", cate_id)
                .field("name", name)
                .finish(),
            WireCmd::FetchZInstantCard { msg_id, .. } => f
                .debug_struct("FetchZInstantCard")
                .field("msg_id", msg_id)
                .field("url", &"..")
                .finish_non_exhaustive(),
            WireCmd::SendTyping {
                thread_id,
                is_group,
            } => f
                .debug_struct("SendTyping")
                .field("thread_id", thread_id)
                .field("is_group", is_group)
                .finish(),
            WireCmd::SendVoice {
                to_id,
                is_group,
                mime,
                duration_secs,
                ..
            } => f
                .debug_struct("SendVoice")
                .field("to_id", to_id)
                .field("is_group", is_group)
                .field("mime", mime)
                .field("duration_secs", duration_secs)
                .field("voice_path", &"..")
                .finish_non_exhaustive(),
            WireCmd::SendQuote { .. } => write!(f, "SendQuote{{..}}"),
            WireCmd::SendContactCard {
                to_id, is_group, ..
            } => f
                .debug_struct("SendContactCard")
                .field("to_id", to_id)
                .field("is_group", is_group)
                .finish_non_exhaustive(),
            WireCmd::FetchGroupMembers { group_id } => f
                .debug_struct("FetchGroupMembers")
                .field("group_id", group_id)
                .finish(),
            WireCmd::CheckFriendStatus { .. } => write!(f, "CheckFriendStatus{{..}}"),
            WireCmd::AddFriend { .. } => write!(f, "AddFriend{{..}}"),
            WireCmd::AcceptFriend { .. } => write!(f, "AcceptFriend{{..}}"),
            WireCmd::RejectFriend { .. } => write!(f, "RejectFriend{{..}}"),
            WireCmd::UndoFriend { .. } => write!(f, "UndoFriend{{..}}"),
            WireCmd::RefreshBoardPins {
                thread_id,
                is_group,
            } => f
                .debug_struct("RefreshBoardPins")
                .field("thread_id", thread_id)
                .field("is_group", is_group)
                .finish(),
            WireCmd::ParseLinkPreview { .. } => write!(f, "ParseLinkPreview{{..}}"),
            WireCmd::SuggestComposerStickers { .. } => {
                write!(f, "SuggestComposerStickers{{..}}")
            }
            WireCmd::FetchVideoThumbnail { key, .. } => f
                .debug_struct("FetchVideoThumbnail")
                .field("key", key)
                .field("url", &"..")
                .finish_non_exhaustive(),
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

/// One remote participant of a group call, keyed by uid so tiles and media
/// flags follow the member identity instead of a display name.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CallParticipant {
    /// Zalo user id of the participant.
    pub uid: String,
    /// Display name when the daemon knows it; the viewer may resolve it from
    /// its group member list when empty.
    pub name: String,
    /// Whether the participant's audio is above the speaking threshold.
    pub speaking: bool,
    /// Whether the participant sent video within the activity window.
    pub has_video: bool,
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
    /// Diff-only roster refresh from the daemon: membership ids that changed,
    /// never a profile dump. Pending friend-request deltas are capture-gated (no
    /// friend-request list shape exists yet), so they are not carried.
    RosterUpdated {
        account: String,
        epoch: u64,
        added_friends: Vec<String>,
        removed_friends: Vec<String>,
        added_groups: Vec<String>,
        removed_groups: Vec<String>,
    },
    MuteSnapshotSynced {
        account: String,
        epoch: u64,
        mute_map: HashMap<String, i64>,
    },
    /// Live mute/unmute of one or more threads controlled from another
    /// device (`act_type: "mute"` socket controls). Mirrors the
    /// `GuiEvent::MuteEventsReceived` payload exactly.
    MuteEventsReceived {
        account: String,
        epoch: u64,
        events: Vec<crate::chat::MuteControlEvent>,
    },
    HistoryThreadsLoaded {
        threads: Vec<Thread>,
        account_uin: String,
        epoch: u64,
        /// True when a user "load older" click asked for this page, so the
        /// viewer grows its window upward. Serde-defaulted to `false` so
        /// frames written before the field existed still decode.
        #[serde(default)]
        user_initiated: bool,
        /// Oldest timestamp (ms) the viewer may keep below the delivered window;
        /// `None` keeps everything. Serde-defaulted so older frames still decode.
        #[serde(default)]
        window_edge_ts: Option<i64>,
    },
    LocalHistoryLoaded {
        request: LocalHistoryRequest,
        thread: Option<Box<Thread>>,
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
    GifSent {
        client_message_id: String,
        thread_id: String,
        msg_id: String,
        gif_id: String,
        gif: crate::chat::GifItem,
    },
    GifSearchResults {
        keyword: String,
        offset: u32,
        items: Vec<crate::chat::GifItem>,
    },
    GifTrendingLoaded {
        offset: u32,
        items: Vec<crate::chat::GifItem>,
    },
    AttachmentSent {
        thread_id: String,
        msg: Box<ChatMessage>,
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
    /// A vanish timer expired: these message ids now hold tombstones.
    VanishExpired {
        thread_id: String,
        expired_ids: Vec<String>,
    },
    /// Message reminders that just came due (claimed by the worker tick).
    ReminderDue(Vec<ReminderItem>),
    TypingEventsReceived(Vec<TypingEvent>),
    SeenEventsReceived(Vec<SeenEvent>),
    /// Result of [`WireCmd::SearchMessages`], tagged with the generation the
    /// viewer sent so stale results are dropped on arrival.
    MessageSearchResults {
        generation: u64,
        hits: Vec<SearchHit>,
    },
    StatusUpdate(String),
    /// Visible toast notice; paired with `GuiEvent::Toast`.
    Toast(String),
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
        /// Whether the peer offered screen sharing (`showShareScreenBtn`);
        /// frames written before the field existed decode as shown.
        #[serde(default = "default_true")]
        show_share_screen_btn: bool,
    },
    /// Screen-share state changed in the active call (local or peer).
    CallScreenShareChanged {
        sharing: bool,
        self_sharing: bool,
        sharer_uid: String,
        sharer_name: String,
        show_share_screen_btn: bool,
        cam_enabled: bool,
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
    DownloadProgress {
        id: u64,
        name: String,
        downloaded: u64,
        total: Option<u64>,
        percent: Option<u8>,
    },
    DownloadFinished {
        id: u64,
        outcome: WireDownloadOutcome,
    },
    ThreadMediaPageLoaded {
        request_seq: u64,
        thread_id: String,
        category: crate::store::ThreadMediaCategory,
        page: Result<crate::store::ThreadMediaPage, String>,
    },
    DocPreviewReady {
        msg_id: String,
        text: String,
        thumb: Option<(Vec<u8>, u32, u32)>,
        total_pages: usize,
        failed_pages: Vec<u32>,
        pages: Vec<WireDocPreviewPage>,
    },
    DocPreviewFailed {
        msg_id: String,
        err: String,
    },
    ClipboardImageReady {
        path: Option<PathBuf>,
        width: u32,
        height: u32,
    },
    /// Terminal result of one [`WireCmd::CopyImageToClipboard`]; `error` is `None` on success, else a stable code (`too_large` / `unavailable`).
    ImageCopiedToClipboard {
        request_id: u64,
        error: Option<String>,
    },
    /// Per-file attachment upload progress pushed by the daemon-side uploader.
    UploadProgress {
        progress: crate::media::UploadBatchProgress,
    },
    /// Answer to [`WireCmd::PrepareAttachments`]: files ready for the composer
    /// queue (with their bounded previews), how many were truncated past the
    /// queue cap, and the paths refused by the preflight with their reason.
    AttachmentsPrepared {
        items: Vec<WirePreparedAttachment>,
        truncated: usize,
        #[serde(default)]
        rejections: Vec<WireRejectedAttachment>,
    },
    /// Terminal result of one forward batch to a single target.
    ForwardFinished {
        target_name: String,
        error: Option<String>,
        sent: usize,
        total: usize,
    },
    /// Persisted composer draft for one thread (empty text when none).
    DraftRestored {
        account: String,
        thread_id: String,
        text: String,
        reply_ref: String,
    },
    /// Outcome of persisting one message's starred state daemon-side;
    /// terminal answer to [`WireCmd::SetMessageStarred`].
    MessageStarred {
        uin: String,
        epoch: u64,
        thread_id: String,
        msg_id: String,
        starred: bool,
        error: Option<String>,
    },
    /// Terminal result of one in-chat thread search.
    ThreadSearchResults {
        thread_id: String,
        query: String,
        request_id: u64,
        match_ids: Vec<String>,
        truncated: bool,
        error: Option<String>,
    },
    /// Answer to [`WireCmd::SetProxy`] (the daemon worker's
    /// `GuiEvent::ProxyUpdated`). Exactly one side is set: `proxy_url`
    /// (`None` in the outer `Some` means the proxy was cleared), or `error`.
    ///
    /// The URL crosses only the `0600` daemon socket back to the GUI that
    /// configured it, and redacts itself in `Debug`; it must never be logged.
    ProxyUpdated {
        proxy_url: Option<RedactedProxyUrl>,
        error: Option<String>,
    },
    /// Detail of one group poll, or why it could not be read; terminal answer
    /// to [`WireCmd::FetchPoll`].
    PollDetailLoaded {
        poll_id: String,
        result: Result<crate::poll::PollDetail, String>,
    },
    /// Outcome of [`WireCmd::VotePoll`]: the reply's options, or the error.
    PollVoted {
        poll_id: String,
        result: Result<Vec<crate::poll::PollOption>, String>,
    },
    /// Outcome of [`WireCmd::CreatePoll`]: the created poll's detail, or the error.
    PollCreated {
        thread_id: String,
        result: Result<crate::poll::PollDetail, String>,
    },
    /// Outcome of [`WireCmd::SharePoll`].
    PollShared {
        poll_id: String,
        result: Result<(), String>,
    },
    /// Outcome of [`WireCmd::LockPoll`], before the detail re-read.
    PollLocked {
        poll_id: String,
        result: Result<(), String>,
    },
    /// Outcome of [`WireCmd::AddPollOption`], before the detail re-read.
    PollOptionAdded {
        poll_id: String,
        result: Result<(), String>,
    },
    /// A fresh QR login code is ready to display; answer to
    /// [`WireCmd::RequestQr`]. Only the rendered image and its validity
    /// window cross the wire — the login token material inside the daemon
    /// worker never leaves the daemon process.
    QrReady {
        qr_image: WireQrImage,
        qr_timeout: u64,
    },
    /// The phone scanned the QR code and confirmed its identity.
    QrScanned {
        name: String,
    },
    /// QR login failed terminally; the login pane shows its retry state.
    QrFailed(String),
    /// Answer to [`WireCmd::SaveMedia`]; `result` is `(file_name, full_path)`.
    MediaSaved {
        url: String,
        result: Result<(String, String), String>,
    },
    /// One decoded sticker, avatar or thumbnail image daemon-side.
    StickerImageReady {
        key: String,
        image: WireDecodedImage,
    },
    /// The sticker image fetch failed; `permanent` marks a failure the
    /// viewer must not retry this session (mirrors the GUI event).
    StickerImageFailed {
        key: String,
        permanent: bool,
    },
    /// Terminal result of one [`WireCmd::FetchBackupImage`]. Exactly one
    /// of `image` / `error` is set: `error` is a stable code (`stale`,
    /// `transient`, `permanent`) mirroring the GUI error classification.
    BackupImageFetched {
        account_id: String,
        generation: u64,
        key: String,
        #[serde(default)]
        image: Option<WireDecodedImage>,
        #[serde(default)]
        error: Option<String>,
    },
    /// One stitched map preview image daemon-side.
    MapImageReady {
        key: String,
        image: WireDecodedImage,
    },
    /// The map preview fetch or decode failed.
    MapImageFailed {
        key: String,
        error: String,
    },
    /// One legacy drawer media page; `request_id` routes it back to the
    /// drawer state that asked for it.
    MediaPageLoaded {
        request_id: u64,
        rows: Vec<crate::store::StoredMessage>,
        has_more: bool,
        error: Option<String>,
    },
    /// Answer to [`WireCmd::FetchSocialProfile`].
    SocialProfileLoaded {
        result: Result<crate::feed::SocialUserProfile, String>,
    },
    /// Answer to [`WireCmd::FetchMySocialAvatars`].
    SocialAvatarsLoaded {
        result: Result<Vec<crate::feed::FeedMedia>, String>,
    },
    /// Answer to [`WireCmd::FetchTimelineFeed`]: the resolved friend profiles
    /// and the rendered timeline items, or the load error.
    SocialTimelineLoaded {
        result: Result<
            (
                Vec<crate::feed::SocialUserProfile>,
                Vec<crate::feed::FeedItem>,
            ),
            String,
        >,
    },
    /// A sticker send was accepted by the server.
    StickerSent {
        client_message_id: String,
        thread_id: String,
        msg_id: String,
        sticker_id: u64,
        cate_id: u64,
        sticker_type: u32,
    },
    /// A reaction was accepted by the server; counts still arrive only
    /// through the reaction echo, never from this acknowledgement.
    Reacted {
        thread_id: String,
        msg_id: String,
        ts: i64,
        reaction: String,
    },
    /// Sticker keyword search results; an empty `items` also answers a
    /// failed search, clearing the viewer's search loading flag.
    StickerSearchResults {
        keyword: String,
        items: Vec<crate::chat::StickerItem>,
    },
    /// Result of pinning or unpinning one message on the group board;
    /// `error` is `Some` when the server rejected the change.
    MessagePinResult {
        thread_id: String,
        msg_id: String,
        pin: bool,
        topic_id: String,
        error: Option<String>,
    },
    /// Terminal result of [`WireCmd::DownloadFile`]; `result` is
    /// `(file_name, full_path)` on success.
    FileDownloaded {
        result: Result<(String, String), String>,
    },
    /// Terminal result of one [`WireCmd::TranslateMessage`]: the
    /// translated text, or why translation did not happen. Both arms
    /// clear the viewer's pending key for the message.
    MessageTranslated {
        thread_id: String,
        msg_id: String,
        result: Result<String, String>,
        generation: u64,
    },
    /// A phone lookup succeeded daemon-side; answer to
    /// [`WireCmd::LookupPhone`]. The profile's phone number redacts
    /// itself in `Debug` (see `PhoneLookupResult`).
    PhoneLookupSuccess(crate::chat::PhoneLookupResult),
    /// A phone lookup failed daemon-side; the error text is shown by
    /// the viewer's phone modal.
    PhoneLookupFailed(String),
    /// Sticker store pack list daemon-side; an empty list also answers
    /// a failed fetch, clearing the viewer's store loading flag. Answer
    /// to [`WireCmd::FetchStickerStore`].
    StickerStoreLoaded(Vec<crate::chat::StickerPackInfo>),
    /// One sticker pack's items daemon-side; an empty `items` also
    /// answers a failed fetch, which lands the pack in the viewer's
    /// failed set so its retry button appears. Answer to
    /// [`WireCmd::FetchStickerPack`].
    StickerPackItemsLoaded {
        cate_id: u64,
        name: String,
        items: Vec<crate::chat::StickerItem>,
    },
    /// One hydrated ZInstant OA card daemon-side; answer to
    /// [`WireCmd::FetchZInstantCard`]. A failed fetch answers with
    /// [`WireEvent::StickerImageFailed`] keyed `zinst_<msg_id>` instead,
    /// mirroring the worker's failure arm.
    ZInstantCardLoaded {
        msg_id: String,
        card: crate::chat::OaRichCard,
    },
    /// Per-message reaction counts from the `chat.reaction` socket channel.
    ///
    /// Counts-only by design: the socket frame carries no message text and
    /// no actor display name, so the daemon cannot build a banner from it —
    /// attached viewers heal counts through their own reaction handler.
    ReactionEventsReceived(Vec<crate::reactions::ReactionEvent>),
    /// Worker persisted a vanish-timer change for one thread; the viewer
    /// applies the new `VanishSetting` on ack.
    VanishSettingChanged {
        thread_id: String,
        duration_sec: i64,
        started_at_sec: i64,
    },
    /// Completion of [`WireCmd::SetSplitPriorityInbox`]; `error` is `Some`
    /// when the server rejected the toggle.
    ArchivedChatStatusUpdated {
        uin: String,
        activation_gen: u64,
        enabled: bool,
        previous: bool,
        op_seq: u64,
        error: Option<String>,
    },
    /// Completion of [`WireCmd::UpdateArchivedThread`]; `error` is `Some`
    /// when the server rejected the move.
    ArchivedThreadUpdated {
        uin: String,
        activation_gen: u64,
        thread_id: String,
        is_group: bool,
        archived: bool,
        previous_archived: bool,
        op_seq: u64,
        version: i64,
        synced_snapshot: Option<(Vec<crate::chat::ArchivedChatItem>, i64)>,
        error: Option<String>,
    },
    /// Result of leaving a group ([`WireCmd::LeaveGroup`]); `success: false`
    /// keeps the viewer's group intact.
    GroupLeft {
        uin: String,
        activation_gen: u64,
        group_id: String,
        success: bool,
        error: Option<String>,
    },
    /// Terminal result of [`WireCmd::DeleteThread`]: `error` is `Some` when
    /// the server rejected the deletion, so the viewer keeps the thread.
    ThreadDeleted {
        thread_id: String,
        is_group: bool,
        error: Option<String>,
    },
    /// Failure of [`WireCmd::SwitchAccount`] (no snapshot, unreadable vault,
    /// bad uin). The success side needs no event of its own: the daemon
    /// answers with a fresh startup snapshot of the switched account.
    AccountSwitchFailed(String),
    /// A quote reply was accepted; answer to [`WireCmd::SendQuote`].
    QuoteSent {
        client_message_id: String,
        thread_id: String,
        text: String,
        msg_id: String,
        quoted: ChatMessage,
    },
    /// A contact card was accepted; answer to
    /// [`WireCmd::SendContactCard`].
    ContactCardSent {
        client_message_id: String,
        thread_id: String,
        msg_id: String,
        contact_uid: String,
    },
    /// One group's member list daemon-side; answer to
    /// [`WireCmd::FetchGroupMembers`].
    GroupMembersLoaded {
        group_id: String,
        members: Vec<crate::chat::SidebarMember>,
    },
    /// Friendship status daemon-side; answer to
    /// [`WireCmd::CheckFriendStatus`] and the friend mutations.
    FriendStatusChecked {
        user_id: String,
        status: crate::chat::FriendshipStatus,
        online: Option<(bool, String)>,
        is_oa: bool,
    },
    /// Server-side pinned board items for one conversation; answer to
    /// [`WireCmd::RefreshBoardPins`]. `error` keeps the read-back failure
    /// explicit so the viewer can leave its cached list in place.
    BoardPinsUpdated {
        thread_id: String,
        topics: Vec<crate::chat::BoardTopic>,
        error: Option<String>,
    },
    /// Parsed link metadata daemon-side; answer to
    /// [`WireCmd::ParseLinkPreview`].
    LinkPreviewReady(crate::chat::LinkMetadata),
    /// Composer sticker suggestions daemon-side; answer to
    /// [`WireCmd::SuggestComposerStickers`]. An empty list also answers a
    /// failed search, clearing the viewer's per-keyword loading entry.
    ComposerStickerSuggestions {
        keyword: String,
        items: Vec<crate::chat::StickerItem>,
    },
    /// Suggestion keywords for the composer sticker tray, fetched once
    /// after login.
    StickerSuggestKeywordsLoaded(Vec<String>),
    /// Split-priority-inbox setting read back from the server; the viewer
    /// applies it when no optimistic toggle is in flight.
    ArchivedChatStatusSynced {
        uin: String,
        activation_gen: u64,
        enabled: bool,
    },
    /// One account's archived conversation list, or `None` when the list
    /// could not be read (the viewer keeps its current state).
    ArchivedChatListSynced {
        uin: String,
        activation_gen: u64,
        items: Option<Vec<crate::chat::ArchivedChatItem>>,
        version: i64,
    },
    /// A scheduled send ran or the scheduled list changed; the viewer
    /// re-reads its local list.
    ScheduledListUpdated,
}

/// Raw RGBA bytes and dimensions of one QR code image on the wire.
///
/// `Debug` prints only the dimensions and byte count, so a `{:?}` of the
/// enclosing [`WireEvent::QrReady`] can never dump the image payload.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireQrImage {
    pub rgba: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

impl std::fmt::Debug for WireQrImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WireQrImage")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("rgba_len", &self.rgba.len())
            .finish()
    }
}

/// One decoded document page on the wire: index, raw RGBA bytes, width,
/// height, and the page PNG bytes.
pub type WireDocPreviewPage = (usize, Vec<u8>, u32, u32, Vec<u8>);

/// Wire form of the GUI download outcome.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum WireDownloadOutcome {
    Saved { file_name: String, path: String },
    Cancelled,
    Failed { error: String },
}

/// Raw RGBA bytes and dimensions of a `ColorImage`, for wire transfer without PNG re-encoding.
pub(crate) fn color_image_raw_rgba(image: &eframe::egui::ColorImage) -> (Vec<u8>, u32, u32) {
    let width = u32::try_from(image.size[0]).unwrap_or(u32::MAX);
    let height = u32::try_from(image.size[1]).unwrap_or(u32::MAX);
    let rgba = image
        .pixels
        .iter()
        .flat_map(|pixel| pixel.to_array())
        .collect();
    (rgba, width, height)
}

/// Rebuild a `ColorImage` from raw RGBA bytes, or `None` when the buffer size does not match.
pub(crate) fn raw_rgba_color_image(
    rgba: &[u8],
    width: u32,
    height: u32,
) -> Option<eframe::egui::ColorImage> {
    let width = usize::try_from(width).ok()?;
    let height = usize::try_from(height).ok()?;
    if width == 0 || height == 0 {
        return None;
    }
    let expected = width.checked_mul(height)?.checked_mul(4)?;
    if rgba.len() != expected {
        return None;
    }
    Some(eframe::egui::ColorImage::from_rgba_unmultiplied(
        [width, height],
        rgba,
    ))
}

/// Encode one decoded image for the wire, or `None` when its raw RGBA
/// payload exceeds [`MAX_WIRE_IMAGE_RGBA_BYTES`] (checked before base64,
/// so an oversize image never costs a wire frame).
pub(crate) fn encode_wire_image(
    image: &eframe::egui::ColorImage,
) -> Option<WireDecodedImage> {
    let (rgba, width, height) = color_image_raw_rgba(image);
    if rgba.is_empty() || rgba.len() > MAX_WIRE_IMAGE_RGBA_BYTES {
        return None;
    }
    Some(WireDecodedImage {
        width,
        height,
        rgba_b64: WireImageRgbaB64(B64.encode(&rgba)),
    })
}

/// Decode one wire image, enforcing the same byte cap on the decoded
/// payload and requiring the dimensions to match it exactly.
pub(crate) fn decode_wire_image(
    image: &WireDecodedImage,
) -> Option<eframe::egui::ColorImage> {
    if image.rgba_b64.0.len() > MAX_WIRE_IMAGE_B64_CHARS {
        return None;
    }
    let rgba = B64.decode(&image.rgba_b64.0).ok()?;
    if rgba.is_empty() || rgba.len() > MAX_WIRE_IMAGE_RGBA_BYTES {
        return None;
    }
    raw_rgba_color_image(&rgba, image.width, image.height)
}

/// Decodes a wire access unit, enforcing the same cap on the decoded bytes.
pub(crate) fn decode_call_au(stream_key: &str, au_b64: &str) -> Option<Vec<u8>> {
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
    /// Account and epoch carried by this event, if any.
    ///
    /// The GUI viewer adopts this identity before injecting the event, so
    /// epoch-scoped handlers do not drop it as stale (ADR 0005 D8).
    pub fn account_epoch(&self) -> Option<(String, u64)> {
        match self {
            WireEvent::Threads { account, epoch, .. } => Some((account.clone(), *epoch)),
            WireEvent::FriendsLoaded { account, epoch, .. } => Some((account.clone(), *epoch)),
            WireEvent::RosterUpdated { account, epoch, .. } => Some((account.clone(), *epoch)),
            WireEvent::MuteSnapshotSynced { account, epoch, .. } => Some((account.clone(), *epoch)),
            WireEvent::MuteEventsReceived { account, epoch, .. } => {
                Some((account.clone(), *epoch))
            }
            WireEvent::HistoryThreadsLoaded {
                account_uin, epoch, ..
            } => Some((account_uin.clone(), *epoch)),
            WireEvent::MessageStarred { uin, epoch, .. } => Some((uin.clone(), *epoch)),
            // Epoch-less by design (a new variant must review this list).
            WireEvent::LocalHistoryLoaded { .. }
            | WireEvent::LoginSuccess { .. }
            | WireEvent::LoginFailed(_)
            | WireEvent::SessionExpired(_)
            | WireEvent::SessionUnreachable(_)
            | WireEvent::LoggedOut
            | WireEvent::MessageSent { .. }
            | WireEvent::GifSent { .. }
            | WireEvent::GifSearchResults { .. }
            | WireEvent::GifTrendingLoaded { .. }
            | WireEvent::AttachmentSent { .. }
            | WireEvent::SendFailed { .. }
            | WireEvent::MessageEdited { .. }
            | WireEvent::MessageDeleted { .. }
            | WireEvent::MessageRecalled { .. }
            | WireEvent::VanishExpired { .. }
            | WireEvent::ReminderDue(_)
            | WireEvent::TypingEventsReceived(_)
            | WireEvent::SeenEventsReceived(_)
            | WireEvent::MessageSearchResults { .. }
            | WireEvent::StatusUpdate(_)
            | WireEvent::Toast(_)
            | WireEvent::RefreshFinished { .. }
            | WireEvent::HistoryReachedStart { .. }
            | WireEvent::HistoryLoadFinished { .. }
            | WireEvent::HistoryStatusUpdate { .. }
            | WireEvent::IncomingCall { .. }
            | WireEvent::CallScreenShareChanged { .. }
            | WireEvent::CallStateChanged(_)
            | WireEvent::CallRejected { .. }
            | WireEvent::CallVideoAu { .. }
            | WireEvent::CallParticipants(_)
            | WireEvent::DownloadProgress { .. }
            | WireEvent::DownloadFinished { .. }
            | WireEvent::ThreadMediaPageLoaded { .. }
            | WireEvent::DocPreviewReady { .. }
            | WireEvent::DocPreviewFailed { .. }
            | WireEvent::ClipboardImageReady { .. }
            | WireEvent::ImageCopiedToClipboard { .. }
            | WireEvent::UploadProgress { .. }
            | WireEvent::AttachmentsPrepared { .. }
            | WireEvent::ForwardFinished { .. }
            | WireEvent::DraftRestored { .. }
            | WireEvent::ThreadSearchResults { .. }
            | WireEvent::PollDetailLoaded { .. }
            | WireEvent::PollVoted { .. }
            | WireEvent::PollCreated { .. }
            | WireEvent::PollShared { .. }
            | WireEvent::PollLocked { .. }
            | WireEvent::PollOptionAdded { .. }
            | WireEvent::QrReady { .. }
            | WireEvent::QrScanned { .. }
            | WireEvent::QrFailed(_)
            | WireEvent::MediaSaved { .. }
            | WireEvent::StickerImageReady { .. }
            | WireEvent::StickerImageFailed { .. }
            | WireEvent::BackupImageFetched { .. }
            | WireEvent::MapImageReady { .. }
            | WireEvent::MapImageFailed { .. }
            | WireEvent::MediaPageLoaded { .. }
            | WireEvent::SocialProfileLoaded { .. }
            | WireEvent::SocialAvatarsLoaded { .. }
            | WireEvent::SocialTimelineLoaded { .. }
            | WireEvent::StickerSent { .. }
            | WireEvent::Reacted { .. }
            | WireEvent::StickerSearchResults { .. }
            | WireEvent::MessagePinResult { .. }
            | WireEvent::FileDownloaded { .. }
            | WireEvent::MessageTranslated { .. }
            | WireEvent::PhoneLookupSuccess(_)
            | WireEvent::PhoneLookupFailed(_)
            | WireEvent::StickerStoreLoaded(_)
            | WireEvent::StickerPackItemsLoaded { .. }
            | WireEvent::ZInstantCardLoaded { .. }
            | WireEvent::ProxyUpdated { .. }
            | WireEvent::QuoteSent { .. }
            | WireEvent::ContactCardSent { .. }
            | WireEvent::GroupMembersLoaded { .. }
            | WireEvent::FriendStatusChecked { .. }
            | WireEvent::BoardPinsUpdated { .. }
            | WireEvent::LinkPreviewReady(_)
            | WireEvent::ComposerStickerSuggestions { .. }
            | WireEvent::StickerSuggestKeywordsLoaded(_)
            | WireEvent::ArchivedChatStatusSynced { .. }
            | WireEvent::ArchivedChatListSynced { .. }
            | WireEvent::ScheduledListUpdated
            | WireEvent::ReactionEventsReceived(_)
            | WireEvent::VanishSettingChanged { .. }
            | WireEvent::ArchivedChatStatusUpdated { .. }
            | WireEvent::ArchivedThreadUpdated { .. }
            | WireEvent::GroupLeft { .. }
            | WireEvent::ThreadDeleted { .. }
            | WireEvent::AccountSwitchFailed(_) => None,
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

    /// Replace the cached preview with the vanish tombstone when an expired
    /// id is (or may be) the preview's source message. The shell carries no
    /// message bodies, so attribution uses `presentation.last_message_id`
    /// when known and fails closed when it is not.
    pub(crate) fn apply_vanish_expired(&mut self, expired_ids: &[String]) -> bool {
        if expired_ids.is_empty() {
            return false;
        }
        let last_id = &self.0.presentation.last_message_id;
        if !last_id.is_empty() && !expired_ids.iter().any(|id| id == last_id) {
            return false;
        }
        if self.0.preview == crate::chat::VANISH_EXPIRED_TEXT {
            return false;
        }
        self.0.preview = crate::chat::VANISH_EXPIRED_TEXT.to_string();
        true
    }

    /// Fold one live mute control event into this shell: matching threads
    /// (same alias rules as the GUI) flip their presentation/unread mute
    /// fields, so a viewer attaching later replays the current state.
    pub(crate) fn apply_mute_event(&mut self, ev: &crate::chat::MuteControlEvent) {
        if self.0.is_group != ev.is_group
            || !crate::unread::mute_key_matches(&ev.thread_id, &self.0.id, self.0.is_group)
        {
            return;
        }
        self.0.presentation.muted = ev.muted;
        self.0.unread.muted = ev.muted;
        self.0.unread.muted_until = ev.muted_until;
        self.0.unread.settings_fresh = true;
        self.0.unread.fresh = true;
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
/// Blocking wait for dedicated daemon/bridge threads; never called on the egui thread.
pub fn idle_wait(duration: std::time::Duration) {
    std::thread::sleep(duration);
}

/// Monotonic deadline for a transport read/write timeout.
#[derive(Debug, Clone, Copy)]
pub struct Deadline(std::time::Instant);

impl Deadline {
    /// A deadline `after` from now.
    pub fn after(after: std::time::Duration) -> Self {
        Self(std::time::Instant::now() + after)
    }

    /// Time left, or `None` once the deadline passed.
    pub fn remaining(self) -> Option<std::time::Duration> {
        self.0.checked_duration_since(std::time::Instant::now())
    }

    /// Time left, saturating to zero once the deadline passed.
    pub fn remaining_saturating(self) -> std::time::Duration {
        self.0.saturating_duration_since(std::time::Instant::now())
    }
}

/// Last-activity stamp shared across the threads of one IPC connection.
#[derive(Debug)]
pub struct ActivityClock(std::sync::Mutex<std::time::Instant>);

impl ActivityClock {
    /// A clock that starts at the current instant.
    pub fn new() -> Self {
        Self(std::sync::Mutex::new(std::time::Instant::now()))
    }

    /// Record activity now.
    pub fn touch(&self) {
        let mut last = self.0.lock().unwrap_or_else(|e| e.into_inner());
        *last = std::time::Instant::now();
    }

    /// Time since the last activity.
    pub fn idle(&self) -> std::time::Duration {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .elapsed()
    }
}

impl Default for ActivityClock {
    fn default() -> Self {
        Self::new()
    }
}

/// Inbound liveness and ping throttle for one attached IPC connection.
#[derive(Debug)]
pub struct IdleTimers {
    last_frame: std::time::Instant,
    last_ping: std::time::Instant,
}

impl IdleTimers {
    /// Timers seeded at the current instant, so a silent peer is noticed.
    pub fn new() -> Self {
        let now = std::time::Instant::now();
        Self {
            last_frame: now,
            last_ping: now,
        }
    }

    /// Age of the last complete inbound frame.
    pub fn frame_idle(&self) -> std::time::Duration {
        self.last_frame.elapsed()
    }

    /// Age of the last ping sent.
    pub fn ping_idle(&self) -> std::time::Duration {
        self.last_ping.elapsed()
    }

    /// A frame arrived: refresh liveness.
    pub fn note_frame(&mut self) {
        self.last_frame = std::time::Instant::now();
    }

    /// A ping was sent: throttle the next one.
    pub fn note_ping(&mut self) {
        self.last_ping = std::time::Instant::now();
    }
}

impl Default for IdleTimers {
    fn default() -> Self {
        Self::new()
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

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use crate::gui::ipc_convert::{wire_cmd_to_worker, worker_cmd_to_wire};
    use crate::gui::{CopyImageError, GuiEvent, WorkerCmd};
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
            body: ServerMsg::Event(Box::new(WireEvent::Threads {
                kind: SnapshotKind::Startup,
                account: "123".to_string(),
                epoch: 9,
                threads: vec![thread],
                name: "An".to_string(),
                avatar: Some("a.png".to_string()),
                send2me_id: "s2m".to_string(),
                is_logged_in: true,
                expired: false,
            })),
        };
        let bytes = serde_json::to_vec(&server_env).expect("server envelope serializes");
        let decoded: Envelope<ServerMsg> =
            serde_json::from_slice(&bytes).expect("server envelope decodes");
        match decoded.body.event() {
            Some(WireEvent::Threads {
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
                client_message_id: "c9".to_string(),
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
                client_message_id,
            }) => {
                assert_eq!(to_id, "t1");
                assert_eq!(text, "chào");
                assert_eq!(client_message_id, "c9");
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
            body: ServerMsg::Event(Box::new(WireEvent::LoggedOut)),
        };
        let bytes = serde_json::to_vec(&unit_server).expect("unit event serializes");
        let decoded: Envelope<ServerMsg> =
            serde_json::from_slice(&bytes).expect("unit event decodes");
        assert!(
            matches!(decoded.body.event(), Some(WireEvent::LoggedOut)),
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
                body: ServerMsg::Event(Box::new(wire)),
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
        let json = serde_json::to_value(ServerMsg::Event(Box::new(wire.clone()))).expect("AU serializes");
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
    fn sticker_image_wire_roundtrips_and_redacts_pixels() {
        let rgba = vec![255, 0, 0, 255, 0, 0, 255, 255];
        let gui = GuiEvent::StickerImageReady {
            key: "stk_1_2".to_string(),
            image: eframe::egui::ColorImage::from_rgba_unmultiplied([2, 1], &rgba),
        };
        let wire = WireEvent::from_gui_event(&gui).expect("StickerImageReady maps to wire");
        let rendered = format!("{wire:?}");
        assert!(
            !rendered.contains(&B64.encode(&rgba)),
            "Debug must never dump image pixels: {rendered}"
        );
        match &wire {
            WireEvent::StickerImageReady { key, image } => {
                assert_eq!(key, "stk_1_2");
                assert_eq!(image.width, 2);
                assert_eq!(image.height, 1);
                assert_eq!(B64.decode(&image.rgba_b64.0).expect("b64"), rgba);
            }
            other => panic!("expected StickerImageReady wire, got {other:?}"),
        }
        match wire.into_gui_event() {
            GuiEvent::StickerImageReady { key, image } => {
                assert_eq!(key, "stk_1_2");
                assert_eq!(image.size, [2, 1]);
                assert_eq!(
                    image.pixels,
                    eframe::egui::ColorImage::from_rgba_unmultiplied([2, 1], &rgba).pixels
                );
            }
            _ => panic!("expected StickerImageReady gui"),
        }
        let gui = GuiEvent::StickerImageFailed {
            key: "stk_1_3".to_string(),
            permanent: true,
        };
        let wire = WireEvent::from_gui_event(&gui).expect("StickerImageFailed maps to wire");
        assert!(matches!(
            wire.into_gui_event(),
            GuiEvent::StickerImageFailed { ref key, permanent: true } if key == "stk_1_3"
        ));
    }

    #[test]
    fn oversize_wire_image_becomes_permanent_failure() {
        let oversize = vec![0u8; 2049 * 2048 * 4];
        let gui = GuiEvent::StickerImageReady {
            key: "hd_big".to_string(),
            image: eframe::egui::ColorImage::from_rgba_unmultiplied(
                [2049, 2048],
                &oversize,
            ),
        };
        let wire = WireEvent::from_gui_event(&gui).expect("oversize maps to a failure event");
        assert!(matches!(
            &wire,
            WireEvent::StickerImageFailed { key, permanent: true } if key == "hd_big"
        ));
        let wire = WireEvent::StickerImageReady {
            key: "hd_big".to_string(),
            image: WireDecodedImage {
                width: 2049,
                height: 2048,
                rgba_b64: WireImageRgbaB64(B64.encode(&oversize)),
            },
        };
        assert!(matches!(
            wire.into_gui_event(),
            GuiEvent::StickerImageFailed { ref key, permanent: true } if key == "hd_big"
        ));
        let mismatched = WireEvent::StickerImageReady {
            key: "stk_bad".to_string(),
            image: WireDecodedImage {
                width: 2,
                height: 2,
                rgba_b64: WireImageRgbaB64(B64.encode([255, 0, 0, 255])),
            },
        };
        assert!(matches!(
            mismatched.into_gui_event(),
            GuiEvent::StickerImageFailed { ref key, permanent: true } if key == "stk_bad"
        ));
    }

    #[test]
    fn backup_image_wire_roundtrips_scope_and_error_codes() {
        use crate::gui::{BackupImageError, BackupMediaScope};
        let rgba = vec![0, 255, 0, 255];
        let permit = std::sync::Arc::new(tokio::sync::Semaphore::new(1))
            .try_acquire_owned()
            .expect("permit available");
        let gui = GuiEvent::BackupImageFetched {
            scope: BackupMediaScope::from_wire("123".to_string(), 3),
            key: "thumb_backup_3_x".to_string(),
            result: Ok((
                eframe::egui::ColorImage::from_rgba_unmultiplied([1, 1], &rgba),
                permit,
            )),
        };
        let wire = WireEvent::from_gui_event(&gui).expect("BackupImageFetched maps to wire");
        match &wire {
            WireEvent::BackupImageFetched {
                account_id,
                generation,
                key,
                image,
                error,
            } => {
                assert_eq!(account_id, "123");
                assert_eq!(*generation, 3);
                assert_eq!(key, "thumb_backup_3_x");
                assert!(image.is_some());
                assert_eq!(*error, None);
            }
            other => panic!("expected BackupImageFetched wire, got {other:?}"),
        }
        match wire.into_gui_event() {
            GuiEvent::BackupImageFetched {
                scope,
                key,
                result: Ok((image, _permit)),
            } => {
                assert_eq!(scope.wire_account_id(), "123");
                assert_eq!(scope.wire_generation(), 3);
                assert_eq!(key, "thumb_backup_3_x");
                assert_eq!(
                    image.pixels,
                    eframe::egui::ColorImage::from_rgba_unmultiplied([1, 1], &rgba).pixels
                );
            }
            _ => panic!("expected BackupImageFetched Ok gui"),
        }
        for (error, code) in [
            (BackupImageError::Stale, "stale"),
            (BackupImageError::Transient, "transient"),
            (BackupImageError::Permanent, "permanent"),
        ] {
            let gui = GuiEvent::BackupImageFetched {
                scope: BackupMediaScope::from_wire("123".to_string(), 3),
                key: "thumb_backup_3_x".to_string(),
                result: Err(error),
            };
            let wire =
                WireEvent::from_gui_event(&gui).expect("BackupImageFetched error maps to wire");
            assert!(matches!(
                &wire,
                WireEvent::BackupImageFetched { image: None, error: Some(e), .. } if e == code
            ));
            match wire.into_gui_event() {
                GuiEvent::BackupImageFetched {
                    result: Err(ref back),
                    ..
                } => assert_eq!(back.wire_code(), code),
                _ => panic!("expected BackupImageFetched Err gui"),
            }
        }
    }

    #[test]
    fn map_and_media_page_wire_roundtrips() {
        let rgba = vec![0, 0, 255, 255];
        let gui = GuiEvent::MapImageReady {
            key: "map_1".to_string(),
            image: eframe::egui::ColorImage::from_rgba_unmultiplied([1, 1], &rgba),
        };
        let wire = WireEvent::from_gui_event(&gui).expect("MapImageReady maps to wire");
        match wire.into_gui_event() {
            GuiEvent::MapImageReady { key, image } => {
                assert_eq!(key, "map_1");
                assert_eq!(
                    image.pixels,
                    eframe::egui::ColorImage::from_rgba_unmultiplied([1, 1], &rgba).pixels
                );
            }
            _ => panic!("expected MapImageReady gui"),
        }
        let gui = GuiEvent::MapImageFailed {
            key: "map_1".to_string(),
            error: "hết mạng".to_string(),
        };
        let wire = WireEvent::from_gui_event(&gui).expect("MapImageFailed maps to wire");
        assert!(matches!(
            wire.into_gui_event(),
            GuiEvent::MapImageFailed { ref key, ref error } if key == "map_1" && error == "hết mạng"
        ));
        let row = crate::store::StoredMessage {
            msg_id: "m1".to_string(),
            thread_id: "t1".to_string(),
            sender_id: "u1".to_string(),
            sender_name: "An".to_string(),
            text: "ảnh".to_string(),
            msg_type: "photo".to_string(),
            ts: 100,
            is_outgoing: false,
            raw_json: "{}".to_string(),
        };
        let gui = GuiEvent::MediaPageLoaded {
            request_id: 42,
            rows: vec![row.clone()],
            has_more: true,
            error: None,
        };
        let wire = WireEvent::from_gui_event(&gui).expect("MediaPageLoaded maps to wire");
        match wire.into_gui_event() {
            GuiEvent::MediaPageLoaded {
                request_id,
                rows,
                has_more,
                error,
            } => {
                assert_eq!(request_id, 42);
                assert_eq!(rows, vec![row]);
                assert!(has_more);
                assert_eq!(error, None);
            }
            _ => panic!("expected MediaPageLoaded gui"),
        }
    }

    #[test]
    fn image_fetch_cmds_roundtrip_worker_wire_worker() {
        use crate::gui::BackupMediaScope;
        let worker = WorkerCmd::FetchStickerImage {
            key: "stk_1_2".to_string(),
            url: "https://example.invalid/s.png".to_string(),
        };
        let wire = worker_cmd_to_wire(&worker).expect("FetchStickerImage is allowlisted");
        assert!(matches!(
            wire_cmd_to_worker(wire),
            Some(WorkerCmd::FetchStickerImage { ref key, ref url })
                if key == "stk_1_2" && url == "https://example.invalid/s.png"
        ));
        let worker = WorkerCmd::FetchBackupImage {
            scope: BackupMediaScope::from_wire("123".to_string(), 3),
            key: "thumb_backup_3_x".to_string(),
            media_id: "m1".to_string(),
        };
        let wire = worker_cmd_to_wire(&worker).expect("FetchBackupImage is allowlisted");
        match &wire {
            WireCmd::FetchBackupImage {
                account_id,
                generation,
                key,
                media_id,
            } => {
                assert_eq!(account_id, "123");
                assert_eq!(*generation, 3);
                assert_eq!(key, "thumb_backup_3_x");
                assert_eq!(media_id, "m1");
            }
            other => panic!("expected FetchBackupImage wire, got {other:?}"),
        }
        match wire_cmd_to_worker(wire) {
            Some(WorkerCmd::FetchBackupImage {
                scope,
                key,
                media_id,
            }) => {
                assert_eq!(scope.wire_account_id(), "123");
                assert_eq!(scope.wire_generation(), 3);
                assert_eq!(key, "thumb_backup_3_x");
                assert_eq!(media_id, "m1");
            }
            _ => panic!("expected FetchBackupImage worker back"),
        }
        let worker = WorkerCmd::FetchMapPreview {
            key: "map_1".to_string(),
            lat: 10.5,
            lon: 106.5,
            zoom: 15,
            width: 300,
            height: 170,
        };
        let wire = worker_cmd_to_wire(&worker).expect("FetchMapPreview is allowlisted");
        assert!(matches!(
            wire_cmd_to_worker(wire),
            Some(WorkerCmd::FetchMapPreview { ref key, lat, lon, zoom: 15, width: 300, height: 170 })
                if key == "map_1" && lat == 10.5 && lon == 106.5
        ));
        let worker = WorkerCmd::LoadMediaPage {
            request_id: 42,
            thread_id: "t1".to_string(),
            has: crate::store::SearchHas::Link,
            before: Some((100, "m9".to_string())),
            limit: 24,
        };
        let wire = worker_cmd_to_wire(&worker).expect("LoadMediaPage is allowlisted");
        assert!(matches!(
            wire_cmd_to_worker(wire),
            Some(WorkerCmd::LoadMediaPage { request_id: 42, ref thread_id, has: crate::store::SearchHas::Link, ref before, limit: 24 })
                if thread_id == "t1" && before == &Some((100, "m9".to_string()))
        ));
    }

    #[test]
    fn feed_cmds_and_events_roundtrip_worker_wire_gui() {
        let worker = WorkerCmd::FetchSocialProfile {
            target_uid: "u1".to_string(),
        };
        let wire = worker_cmd_to_wire(&worker).expect("FetchSocialProfile is allowlisted");
        assert!(matches!(
            wire_cmd_to_worker(wire),
            Some(WorkerCmd::FetchSocialProfile { ref target_uid }) if target_uid == "u1"
        ));

        let worker = WorkerCmd::FetchMySocialAvatars { page: 3, count: 20 };
        let wire = worker_cmd_to_wire(&worker).expect("FetchMySocialAvatars is allowlisted");
        assert!(matches!(
            wire_cmd_to_worker(wire),
            Some(WorkerCmd::FetchMySocialAvatars { page: 3, count: 20 })
        ));

        let worker = WorkerCmd::FetchTimelineFeed {
            friend_uids: vec!["u1".to_string(), "u2".to_string()],
            shared_media_by_uid: HashMap::from([(
                "u1".to_string(),
                vec![crate::feed::FeedMedia {
                    photo_id: "p1".to_string(),
                    media_type: "image".to_string(),
                    url: "https://img.invalid/1.jpg".to_string(),
                    thumbnail: "https://img.invalid/1t.jpg".to_string(),
                    width: 640,
                    height: 480,
                }],
            )]),
        };
        let wire = worker_cmd_to_wire(&worker).expect("FetchTimelineFeed is allowlisted");
        match wire_cmd_to_worker(wire) {
            Some(WorkerCmd::FetchTimelineFeed {
                friend_uids,
                shared_media_by_uid,
            }) => {
                assert_eq!(friend_uids, vec!["u1".to_string(), "u2".to_string()]);
                let media = &shared_media_by_uid["u1"][0];
                assert_eq!(media.photo_id, "p1");
                assert_eq!(media.url, "https://img.invalid/1.jpg");
                assert_eq!(media.width, 640);
                assert_eq!(media.height, 480);
            }
            _ => panic!("expected FetchTimelineFeed worker back"),
        }

        let profile = crate::feed::SocialUserProfile {
            uid: "u1".to_string(),
            username: "an".to_string(),
            display_name: "An".to_string(),
            zalo_name: "An".to_string(),
            avatar_url: "a.png".to_string(),
            cover_url: "c.png".to_string(),
            gender: 1,
            sdob: "1990-01-01".to_string(),
            status: "chào".to_string(),
            is_friend: true,
            last_action_time: Some(1_700_000_000),
        };
        let wire = WireEvent::from_gui_event(&GuiEvent::SocialProfileLoaded(Ok(
            profile.clone(),
        )))
        .expect("SocialProfileLoaded maps to wire");
        match wire.into_gui_event() {
            GuiEvent::SocialProfileLoaded(Ok(back)) => {
                assert_eq!(back.uid, "u1");
                assert_eq!(back.display_name, "An");
                assert_eq!(back.status, "chào");
                assert_eq!(back.last_action_time, Some(1_700_000_000));
            }
            _ => panic!("expected SocialProfileLoaded ok"),
        }
        let wire = WireEvent::from_gui_event(&GuiEvent::SocialProfileLoaded(Err(
            "lỗi mạng".to_string(),
        )))
        .expect("SocialProfileLoaded error maps to wire");
        assert!(matches!(
            wire.into_gui_event(),
            GuiEvent::SocialProfileLoaded(Err(ref e)) if e == "lỗi mạng"
        ));

        let media = crate::feed::FeedMedia {
            photo_id: "p1".to_string(),
            media_type: "image".to_string(),
            url: "https://img.invalid/1.jpg".to_string(),
            thumbnail: "https://img.invalid/1t.jpg".to_string(),
            width: 640,
            height: 480,
        };
        let wire = WireEvent::from_gui_event(&GuiEvent::SocialAvatarsLoaded(Ok(vec![
            media.clone(),
        ])))
        .expect("SocialAvatarsLoaded maps to wire");
        match wire.into_gui_event() {
            GuiEvent::SocialAvatarsLoaded(Ok(photos)) => {
                assert_eq!(photos.len(), 1);
                assert_eq!(photos[0].photo_id, "p1");
                assert_eq!(photos[0].thumbnail, "https://img.invalid/1t.jpg");
            }
            _ => panic!("expected SocialAvatarsLoaded ok"),
        }

        let item = crate::feed::FeedItem {
            feed_id: "f1".to_string(),
            author: crate::feed::FeedAuthor {
                uid: "u1".to_string(),
                display_name: "An".to_string(),
                avatar_url: "a.png".to_string(),
            },
            date_str: "hôm nay".to_string(),
            content: "xin chào".to_string(),
            status_badge: Some("bạn bè".to_string()),
            media_list: vec![media],
            reaction: crate::feed::FeedReaction {
                like_count: 2,
                comment_count: 1,
                is_liked: false,
                top_reactions: vec!["like".to_string()],
            },
            comments: vec![crate::feed::FeedComment {
                comment_id: "c1".to_string(),
                author_name: "Bình".to_string(),
                author_uid: "u2".to_string(),
                content: "hay quá".to_string(),
                timestamp_str: "1 phút".to_string(),
            }],
            timestamp_ms: 1_700_000_000_000,
        };
        let gui = GuiEvent::SocialTimelineLoaded(Ok((vec![profile], vec![item])));
        let wire = WireEvent::from_gui_event(&gui).expect("SocialTimelineLoaded maps to wire");
        match wire.into_gui_event() {
            GuiEvent::SocialTimelineLoaded(Ok((profiles, items))) => {
                assert_eq!(profiles.len(), 1);
                assert_eq!(profiles[0].uid, "u1");
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].feed_id, "f1");
                assert_eq!(items[0].content, "xin chào");
                assert_eq!(items[0].status_badge.as_deref(), Some("bạn bè"));
                assert_eq!(items[0].media_list.len(), 1);
                assert_eq!(items[0].reaction.like_count, 2);
                assert_eq!(items[0].comments.len(), 1);
                assert_eq!(items[0].comments[0].content, "hay quá");
                assert_eq!(items[0].timestamp_ms, 1_700_000_000_000);
            }
            _ => panic!("expected SocialTimelineLoaded ok"),
        }

        let gui = GuiEvent::SocialTimelineLoaded(Err("mất kết nối".to_string()));
        let owned = WireEvent::from_gui_event_owned(gui).expect("owned timeline maps to wire");
        assert!(matches!(
            owned.into_gui_event(),
            GuiEvent::SocialTimelineLoaded(Err(ref e)) if e == "mất kết nối"
        ));
    }

    #[test]
    fn attachment_cmds_roundtrip_worker_wire_worker() {
        let worker = WorkerCmd::PrepareAttachments {
            paths: vec![
                PathBuf::from("/tmp/ảnh.png"),
                PathBuf::from("/tmp/tài liệu.pdf"),
            ],
        };
        let wire = worker_cmd_to_wire(&worker).expect("PrepareAttachments is allowlisted");
        match wire_cmd_to_worker(wire) {
            Some(WorkerCmd::PrepareAttachments { paths }) => assert_eq!(
                paths,
                vec![
                    PathBuf::from("/tmp/ảnh.png"),
                    PathBuf::from("/tmp/tài liệu.pdf")
                ]
            ),
            _ => panic!("expected PrepareAttachments back"),
        }
        let worker = WorkerCmd::SendAttachments {
            to_id: "t1".to_string(),
            is_group: true,
            items: vec![crate::chat::SendAttachmentItem {
                id: 5,
                path: PathBuf::from("/tmp/ảnh.png"),
                kind: crate::chat::SendKind::Photo,
            }],
            caption: "chú thích".to_string(),
            original_hd: true,
        };
        let wire = worker_cmd_to_wire(&worker).expect("SendAttachments is allowlisted");
        match wire_cmd_to_worker(wire) {
            Some(WorkerCmd::SendAttachments {
                to_id,
                is_group,
                items,
                caption,
                original_hd,
            }) => {
                assert_eq!(to_id, "t1");
                assert!(is_group);
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].id, 5);
                assert_eq!(items[0].kind, crate::chat::SendKind::Photo);
                assert_eq!(items[0].path, PathBuf::from("/tmp/ảnh.png"));
                assert_eq!(caption, "chú thích");
                assert!(original_hd);
            }
            _ => panic!("expected SendAttachments back"),
        }
    }

    #[test]
    fn attachments_prepared_roundtrips_gui_wire_gui() {
        use crate::gui::attachments::{PreparedAttachment, PreparedBatch, RejectedAttachment};
        let gui = GuiEvent::AttachmentsPrepared(PreparedBatch {
            items: vec![PreparedAttachment {
                path: PathBuf::from("/tmp/ảnh.png"),
                preview: None,
            }],
            truncated: 2,
            rejected: vec![RejectedAttachment {
                path: PathBuf::from("/tmp/rỗng.bin"),
                reason: "tệp rỗng (0 byte)".to_string(),
            }],
        });
        let wire = WireEvent::from_gui_event(&gui).expect("AttachmentsPrepared maps to wire");
        match wire.into_gui_event() {
            GuiEvent::AttachmentsPrepared(batch) => {
                assert_eq!(batch.items.len(), 1);
                assert_eq!(batch.items[0].path, PathBuf::from("/tmp/ảnh.png"));
                assert!(batch.items[0].preview.is_none());
                assert_eq!(batch.truncated, 2);
                assert_eq!(batch.rejected.len(), 1);
                assert_eq!(batch.rejected[0].reason, "tệp rỗng (0 byte)");
            }
            _ => panic!("expected AttachmentsPrepared gui event"),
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
            WireEvent::from_gui_event(&GuiEvent::LocalDataWiped).is_none(),
            "non-M1 events stay in-process"
        );

        for (user_initiated, window_edge_ts) in [
            (true, Some(1_700_000_000_000)),
            (false, None),
        ] {
            let gui_event = GuiEvent::HistoryThreadsLoaded {
                threads: vec![Thread::default()],
                account_uin: "123".to_string(),
                epoch: 4,
                user_initiated,
                window_edge_ts,
            };
            let wire =
                WireEvent::from_gui_event(&gui_event).expect("HistoryThreadsLoaded maps to wire");
            match wire.into_gui_event() {
                GuiEvent::HistoryThreadsLoaded {
                    threads,
                    account_uin,
                    epoch,
                    user_initiated: back_initiated,
                    window_edge_ts: back,
                } => {
                    assert_eq!(threads.len(), 1);
                    assert_eq!(account_uin, "123");
                    assert_eq!(epoch, 4);
                    assert_eq!(
                        back_initiated, user_initiated,
                        "user_initiated survives both ways"
                    );
                    assert_eq!(back, window_edge_ts, "window edge survives both ways");
                }
                _ => panic!("expected HistoryThreadsLoaded back"),
            }
            let owned_wire = WireEvent::from_gui_event_owned(gui_event)
                .expect("HistoryThreadsLoaded owned maps to wire");
            match owned_wire {
                WireEvent::HistoryThreadsLoaded {
                    user_initiated: owned_initiated,
                    ..
                } => assert_eq!(
                    owned_initiated, user_initiated,
                    "owned conversion preserves user_initiated"
                ),
                _ => panic!("expected HistoryThreadsLoaded owned wire"),
            }
        }

        let roster = GuiEvent::RosterUpdated {
            account: "123".to_string(),
            epoch: 4,
            added_friends: vec!["f1".to_string()],
            removed_friends: vec!["f0".to_string()],
            added_groups: vec!["g1".to_string()],
            removed_groups: vec![],
        };
        let wire = WireEvent::from_gui_event(&roster).expect("RosterUpdated maps to wire");
        assert_eq!(
            wire.account_epoch(),
            Some(("123".to_string(), 4)),
            "roster event reports its account and epoch"
        );
        let json = serde_json::to_value(&wire).expect("roster wire serializes");
        assert_eq!(json["type"], serde_json::json!("roster_updated"));
        assert!(
            json["c"].get("added_friends").is_some() && json["c"].get("removed_groups").is_some(),
            "roster payload carries only the membership delta fields"
        );
        match wire.into_gui_event() {
            GuiEvent::RosterUpdated {
                added_friends,
                removed_friends,
                added_groups,
                removed_groups,
                ..
            } => {
                assert_eq!(added_friends, vec!["f1".to_string()]);
                assert_eq!(removed_friends, vec!["f0".to_string()]);
                assert_eq!(added_groups, vec!["g1".to_string()]);
                assert!(removed_groups.is_empty());
            }
            _ => panic!("wire RosterUpdated maps back to RosterUpdated"),
}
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
            client_message_id: "c7".to_string(),
        };
        let wire_cmd = worker_cmd_to_wire(&worker_cmd).expect("SendMessage is allowlisted");
        let back = wire_cmd_to_worker(wire_cmd).expect("SendMessage converts back");
        assert!(
            matches!(back, WorkerCmd::SendMessage { ref to_id, ref text, ref client_message_id, is_group: true } if to_id == "t1" && text == "hi" && client_message_id == "c7"),
            "SendMessage survives the worker/wire roundtrip"
        );
        assert!(
            worker_cmd_to_wire(&WorkerCmd::TriggerScreenshot).is_none(),
            "non-allowlisted commands do not cross the wire"
        );
        let forward_cmd = WorkerCmd::Forward {
            target_id: "t2".to_string(),
            target_is_group: true,
            msg: ChatMessage {
                id: "m1".to_string(),
                text: "chào".to_string(),
                ..Default::default()
            },
            target_name: "Bình".to_string(),
        };
        let forward_wire =
            worker_cmd_to_wire(&forward_cmd).expect("Forward is allowlisted");
        assert!(
            matches!(
                forward_wire,
                WireCmd::ForwardMany { ref target_id, target_is_group: true, ref msgs, ref target_name }
                    if target_id == "t2" && msgs.len() == 1 && msgs[0].id == "m1" && target_name == "Bình"
            ),
            "Forward maps to a one-message ForwardMany"
        );
        assert!(matches!(
            wire_cmd_to_worker(forward_wire),
            Some(WorkerCmd::ForwardMany { .. })
        ));

        let draft_cmd = WorkerCmd::SaveDraft {
            uin: "123".to_string(),
            thread_id: "t1".to_string(),
            text: "nháp".to_string(),
            reply_ref: "m9".to_string(),
        };
        let draft_wire = worker_cmd_to_wire(&draft_cmd).expect("SaveDraft is allowlisted");
        assert!(
            matches!(
                wire_cmd_to_worker(draft_wire),
                Some(WorkerCmd::SaveDraft { ref uin, ref thread_id, ref text, ref reply_ref })
                    if uin == "123" && thread_id == "t1" && text == "nháp" && reply_ref == "m9"
            ),
            "SaveDraft survives the worker/wire roundtrip"
        );

        let star_cmd = WorkerCmd::SetMessageStarred {
            uin: "123".to_string(),
            epoch: 3,
            thread_id: "t1".to_string(),
            msg_id: "m9".to_string(),
            starred: true,
        };
        let star_wire = worker_cmd_to_wire(&star_cmd).expect("SetMessageStarred is allowlisted");
        assert!(
            matches!(
                wire_cmd_to_worker(star_wire),
                Some(WorkerCmd::SetMessageStarred { ref uin, epoch: 3, ref thread_id, ref msg_id, starred: true })
                    if uin == "123" && thread_id == "t1" && msg_id == "m9"
            ),
            "SetMessageStarred survives the worker/wire roundtrip"
        );

        // In-chat search survives the worker/wire roundtrip both ways.
        let search_cmd = WorkerCmd::SearchThreadMessages {
            thread_id: "t1".to_string(),
            query: "chào".to_string(),
            request_id: 7,
        };
        let wire_cmd =
            worker_cmd_to_wire(&search_cmd).expect("SearchThreadMessages is allowlisted");
        assert!(matches!(
            wire_cmd_to_worker(wire_cmd),
            Some(WorkerCmd::SearchThreadMessages { ref thread_id, ref query, request_id: 7 })
                if thread_id == "t1" && query == "chào"
        ));

        assert!(matches!(
            worker_cmd_to_wire(&WorkerCmd::RefreshThreads),
            Some(WireCmd::RefreshThreads { manual: false })
        ));
        assert!(matches!(
            wire_cmd_to_worker(WireCmd::RefreshThreads { manual: false }),
            Some(WorkerCmd::RefreshThreads)
        ));
        assert!(matches!(
            worker_cmd_to_wire(&WorkerCmd::RefreshThreadsManual),
            Some(WireCmd::RefreshThreads { manual: true })
        ));
        assert!(matches!(
            wire_cmd_to_worker(WireCmd::RefreshThreads { manual: true }),
            Some(WorkerCmd::RefreshThreadsManual)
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
            Some(WorkerCmd::SearchMessages { ref query, generation: 7 }) if query == "from:An has:image"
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

    #[test]
    fn vanish_and_reminder_events_survive_the_wire() {
        let wire = WireEvent::from_gui_event(&GuiEvent::VanishExpired {
            thread_id: "t1".to_string(),
            expired_ids: vec!["m1".to_string(), "m2".to_string()],
        })
        .expect("VanishExpired crosses the wire");
        match wire.into_gui_event() {
            GuiEvent::VanishExpired {
                thread_id,
                expired_ids,
            } => {
                assert_eq!(thread_id, "t1");
                assert_eq!(expired_ids, ["m1", "m2"]);
            }
            _ => panic!("expected VanishExpired back"),
        }

        let wire = WireEvent::from_gui_event(&GuiEvent::ReminderDue(vec![ReminderItem {
            id: 7,
            thread_id: "t1".to_string(),
            msg_id: "m1".to_string(),
            due_at: 1_700_000_000,
            text_preview: "nhắc".to_string(),
            created_at: 1_699_999_000,
        }]))
        .expect("ReminderDue crosses the wire");
        match wire.into_gui_event() {
            GuiEvent::ReminderDue(items) => {
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].msg_id, "m1");
            }
            _ => panic!("expected ReminderDue back"),
        }
    }

    #[test]
    fn media_wire_conversions_preserve_every_field() {
        let progress = GuiEvent::DownloadProgress {
            id: 11,
            name: "video.mp4".to_string(),
            downloaded: 2048,
            total: Some(4096),
            percent: Some(50),
        };
        let wire = WireEvent::from_gui_event(&progress).expect("DownloadProgress maps to wire");
        match &wire {
            WireEvent::DownloadProgress {
                id,
                name,
                downloaded,
                total,
                percent,
            } => {
                assert_eq!(*id, 11);
                assert_eq!(name, "video.mp4");
                assert_eq!(*downloaded, 2048);
                assert_eq!(*total, Some(4096));
                assert_eq!(*percent, Some(50));
            }
            other => panic!("expected DownloadProgress wire, got {other:?}"),
        }
        match wire.into_gui_event() {
            GuiEvent::DownloadProgress {
                id,
                name,
                downloaded,
                total,
                percent,
            } => {
                assert_eq!(id, 11);
                assert_eq!(name, "video.mp4");
                assert_eq!(downloaded, 2048);
                assert_eq!(total, Some(4096));
                assert_eq!(percent, Some(50));
            }
            _ => panic!("expected DownloadProgress gui"),
        }

        for outcome in [
            crate::gui::DownloadOutcome::Saved {
                file_name: "video.mp4".to_string(),
                path: "/home/user/Downloads/video.mp4".to_string(),
            },
            crate::gui::DownloadOutcome::Cancelled,
            crate::gui::DownloadOutcome::Failed("hết dung lượng".to_string()),
        ] {
            let gui = GuiEvent::DownloadFinished {
                id: 12,
                outcome: outcome.clone(),
            };
            let wire = WireEvent::from_gui_event(&gui).expect("DownloadFinished maps to wire");
            match &wire {
                WireEvent::DownloadFinished { id, outcome: wire_outcome } => {
                    assert_eq!(*id, 12);
                    match (&outcome, wire_outcome) {
                        (
                            crate::gui::DownloadOutcome::Saved {
                                file_name,
                                path,
                            },
                            WireDownloadOutcome::Saved {
                                file_name: wire_name,
                                path: wire_path,
                            },
                        ) => {
                            assert_eq!(wire_name, file_name);
                            assert_eq!(wire_path, path);
                        }
                        (crate::gui::DownloadOutcome::Cancelled, WireDownloadOutcome::Cancelled) => {}
                        (
                            crate::gui::DownloadOutcome::Failed(error),
                            WireDownloadOutcome::Failed { error: wire_error },
                        ) => assert_eq!(wire_error, error),
                        _ => panic!("DownloadFinished outcome variant changed"),
                    }
                }
                other => panic!("expected DownloadFinished wire, got {other:?}"),
            }
            match wire.into_gui_event() {
                GuiEvent::DownloadFinished { id, outcome: back } => {
                    assert_eq!(id, 12);
                    assert_eq!(back, outcome);
                }
                _ => panic!("expected DownloadFinished gui"),
            }
        }

        let row = crate::store::ThreadMediaRow {
            msg_id: "m9".to_string(),
            url: "https://example.invalid/f.pdf".to_string(),
            backup_url: "backup-media:m9".to_string(),
            name: "f.pdf".to_string(),
            ts: 1234,
            ..Default::default()
        };
        let page = crate::store::ThreadMediaPage {
            category: crate::store::ThreadMediaCategory::Files,
            rows: vec![row],
            next_cursor: Some("1234|m9".to_string()),
            has_more: true,
        };
        for page_result in [Ok(page.clone()), Err("lỗi kho".to_string())] {
            let gui = GuiEvent::ThreadMediaPageLoaded {
                request_seq: 77,
                thread_id: "t9".to_string(),
                category: crate::store::ThreadMediaCategory::Files,
                page: page_result.clone(),
            };
            let wire = WireEvent::from_gui_event(&gui).expect("ThreadMediaPageLoaded maps to wire");
            match &wire {
                WireEvent::ThreadMediaPageLoaded {
                    request_seq,
                    thread_id,
                    category,
                    page: wire_page,
                } => {
                    assert_eq!(*request_seq, 77);
                    assert_eq!(thread_id, "t9");
                    assert_eq!(*category, crate::store::ThreadMediaCategory::Files);
                    assert_eq!(wire_page, &page_result);
                    if let Ok(wire_ok) = wire_page {
                        assert_eq!(wire_ok.rows[0].backup_url, "backup-media:m9");
                    }
                }
                other => panic!("expected ThreadMediaPageLoaded wire, got {other:?}"),
            }
            match wire.into_gui_event() {
                GuiEvent::ThreadMediaPageLoaded {
                    request_seq,
                    thread_id,
                    category,
                    page: back_page,
                } => {
                    assert_eq!(request_seq, 77);
                    assert_eq!(thread_id, "t9");
                    assert_eq!(category, crate::store::ThreadMediaCategory::Files);
                    assert_eq!(back_page, page_result);
                    if let Ok(back_ok) = &back_page {
                        assert_eq!(back_ok.rows[0].backup_url, "backup-media:m9");
                    }
                }
                _ => panic!("expected ThreadMediaPageLoaded gui"),
            }
        }

        let wire_cmd = worker_cmd_to_wire(&WorkerCmd::CancelDownload { id: 99 })
            .expect("CancelDownload maps to wire");
        assert!(matches!(wire_cmd, WireCmd::CancelDownload { id: 99 }));
        match wire_cmd_to_worker(wire_cmd) {
            Some(WorkerCmd::CancelDownload { id }) => assert_eq!(id, 99),
            _ => panic!("expected CancelDownload worker"),
        }

        for cursor in [Some("1000|m1".to_string()), None] {
            let worker = WorkerCmd::LoadThreadMediaPage {
                thread_id: "t1".to_string(),
                category: crate::store::ThreadMediaCategory::PhotosVideos,
                cursor: cursor.clone(),
                limit: 30,
                request_seq: 55,
            };
            let wire_cmd = worker_cmd_to_wire(&worker).expect("LoadThreadMediaPage maps to wire");
            match &wire_cmd {
                WireCmd::LoadThreadMediaPage {
                    thread_id,
                    category,
                    cursor: wire_cursor,
                    limit,
                    request_seq,
                } => {
                    assert_eq!(thread_id, "t1");
                    assert_eq!(*category, crate::store::ThreadMediaCategory::PhotosVideos);
                    assert_eq!(wire_cursor, &cursor);
                    assert_eq!(*limit, 30);
                    assert_eq!(*request_seq, 55);
                }
                other => panic!("expected LoadThreadMediaPage wire, got {other:?}"),
            }
            match wire_cmd_to_worker(wire_cmd) {
                Some(WorkerCmd::LoadThreadMediaPage {
                    thread_id,
                    category,
                    cursor: back_cursor,
                    limit,
                    request_seq,
                }) => {
                    assert_eq!(thread_id, "t1");
                    assert_eq!(category, crate::store::ThreadMediaCategory::PhotosVideos);
                    assert_eq!(back_cursor, cursor);
                    assert_eq!(limit, 30);
                    assert_eq!(request_seq, 55);
                }
                _ => panic!("expected LoadThreadMediaPage worker"),
            }
        }

        let worker = WorkerCmd::FetchDocPreview {
            msg_id: "m1".to_string(),
            url: "https://example.invalid/doc.pdf".to_string(),
            file_name: "doc.pdf".to_string(),
        };
        let wire_cmd = worker_cmd_to_wire(&worker).expect("FetchDocPreview maps to wire");
        match &wire_cmd {
            WireCmd::FetchDocPreview {
                msg_id,
                url,
                file_name,
            } => {
                assert_eq!(msg_id, "m1");
                assert_eq!(url, "https://example.invalid/doc.pdf");
                assert_eq!(file_name, "doc.pdf");
            }
            other => panic!("expected FetchDocPreview wire, got {other:?}"),
        }
        match wire_cmd_to_worker(wire_cmd) {
            Some(WorkerCmd::FetchDocPreview {
                msg_id,
                url,
                file_name,
            }) => {
                assert_eq!(msg_id, "m1");
                assert_eq!(url, "https://example.invalid/doc.pdf");
                assert_eq!(file_name, "doc.pdf");
            }
            _ => panic!("expected FetchDocPreview worker"),
        }

        let wire_cmd =
            worker_cmd_to_wire(&WorkerCmd::ReadClipboardImage).expect("ReadClipboardImage maps");
        assert!(matches!(wire_cmd, WireCmd::ReadClipboardImage));
        assert!(matches!(
            wire_cmd_to_worker(wire_cmd),
            Some(WorkerCmd::ReadClipboardImage)
        ));

        let thumb_rgba = vec![255, 0, 0, 255, 0, 0, 255, 255];
        let page0_rgba = vec![0, 255, 0, 255, 255, 255, 0, 255];
        let gui = GuiEvent::DocPreviewReady {
            msg_id: "m1".to_string(),
            text: "nội dung".to_string(),
            thumb: Some(eframe::egui::ColorImage::from_rgba_unmultiplied(
                [2, 1],
                &thumb_rgba,
            )),
            total_pages: 4,
            failed_pages: vec![1, 3],
            pages: vec![
                (
                    0,
                    eframe::egui::ColorImage::from_rgba_unmultiplied([1, 2], &page0_rgba),
                    std::sync::Arc::new(vec![9, 8, 7]),
                ),
                (
                    2,
                    eframe::egui::ColorImage::from_rgba_unmultiplied([1, 1], &[255, 255, 255, 255]),
                    std::sync::Arc::new(vec![1]),
                ),
            ],
        };
        let wire = WireEvent::from_gui_event(&gui).expect("DocPreviewReady maps to wire");
        assert_eq!(wire.account_epoch(), None);
        match &wire {
            WireEvent::DocPreviewReady {
                msg_id,
                text,
                thumb,
                total_pages,
                failed_pages,
                pages,
            } => {
                assert_eq!(msg_id, "m1");
                assert_eq!(text, "nội dung");
                assert_eq!(thumb, &Some((thumb_rgba.clone(), 2, 1)));
                assert_eq!(*total_pages, 4);
                assert_eq!(failed_pages, &vec![1, 3]);
                assert_eq!(pages.len(), 2);
                assert_eq!(pages[0], (0, page0_rgba.clone(), 1, 2, vec![9, 8, 7]));
                assert_eq!(
                    pages[1],
                    (2, vec![255, 255, 255, 255], 1, 1, vec![1])
                );
            }
            other => panic!("expected DocPreviewReady wire, got {other:?}"),
        }
        match wire.into_gui_event() {
            GuiEvent::DocPreviewReady {
                msg_id,
                text,
                thumb,
                total_pages,
                failed_pages,
                pages,
            } => {
                assert_eq!(msg_id, "m1");
                assert_eq!(text, "nội dung");
                let thumb = thumb.expect("thumb survives");
                assert_eq!(thumb.size, [2, 1]);
                assert_eq!(thumb.pixels, eframe::egui::ColorImage::from_rgba_unmultiplied([2, 1], &thumb_rgba).pixels);
                assert_eq!(total_pages, 4);
                assert_eq!(failed_pages, vec![1, 3]);
                assert_eq!(pages.len(), 2);
                assert_eq!(pages[0].0, 0);
                assert_eq!(pages[0].1.size, [1, 2]);
                assert_eq!(pages[0].1.pixels, eframe::egui::ColorImage::from_rgba_unmultiplied([1, 2], &page0_rgba).pixels);
                assert_eq!(*pages[0].2, vec![9, 8, 7]);
                assert_eq!(pages[1].0, 2);
                assert_eq!(pages[1].1.size, [1, 1]);
                assert_eq!(*pages[1].2, vec![1]);
            }
            _ => panic!("expected DocPreviewReady gui"),
        }

        let gui = GuiEvent::DocPreviewFailed {
            msg_id: "m2".to_string(),
            err: "quá lớn".to_string(),
        };
        let wire = WireEvent::from_gui_event(&gui).expect("DocPreviewFailed maps to wire");
        assert!(matches!(&wire, WireEvent::DocPreviewFailed { msg_id, err } if msg_id == "m2" && err == "quá lớn"));
        assert!(matches!(wire.into_gui_event(), GuiEvent::DocPreviewFailed { ref msg_id, ref err } if msg_id == "m2" && err == "quá lớn"));

        for (path, width, height) in [(Some(PathBuf::from("/tmp/clip.png")), 640, 480), (None, 0, 0)] {
            let gui = GuiEvent::ClipboardImageReady {
                path: path.clone(),
                width,
                height,
            };
            let wire = WireEvent::from_gui_event(&gui).expect("ClipboardImageReady maps to wire");
            match &wire {
                WireEvent::ClipboardImageReady {
                    path: wire_path,
                    width: wire_width,
                    height: wire_height,
                } => {
                    assert_eq!(wire_path, &path);
                    assert_eq!(*wire_width, width);
                    assert_eq!(*wire_height, height);
                }
                other => panic!("expected ClipboardImageReady wire, got {other:?}"),
            }
            match wire.into_gui_event() {
                GuiEvent::ClipboardImageReady {
                    path: back_path,
                    width: back_width,
                    height: back_height,
                } => {
                    assert_eq!(back_path, path);
                    assert_eq!(back_width, width);
                    assert_eq!(back_height, height);
                }
                _ => panic!("expected ClipboardImageReady gui"),
            }
        }
    }

    #[test]
    fn copy_image_wire_conversions_preserve_every_field() {
        let worker = WorkerCmd::CopyImageToClipboard {
            request_id: 9,
            url: "https://example.invalid/photo.jpg".to_string(),
        };
        let wire_cmd = worker_cmd_to_wire(&worker).expect("CopyImageToClipboard maps to wire");
        match &wire_cmd {
            WireCmd::CopyImageToClipboard { request_id, url } => {
                assert_eq!(*request_id, 9);
                assert_eq!(url, "https://example.invalid/photo.jpg");
            }
            other => panic!("expected CopyImageToClipboard wire, got {other:?}"),
        }
        match wire_cmd_to_worker(wire_cmd) {
            Some(WorkerCmd::CopyImageToClipboard { request_id, url }) => {
                assert_eq!(request_id, 9);
                assert_eq!(url, "https://example.invalid/photo.jpg");
            }
            _ => panic!("expected CopyImageToClipboard worker"),
        }

        for (result, code) in [
            (Ok(()), None),
            (Err(CopyImageError::TooLarge), Some("too_large")),
            (Err(CopyImageError::Unavailable), Some("unavailable")),
        ] {
            let gui = GuiEvent::ImageCopiedToClipboard { request_id: 9, result };
            let wire = WireEvent::from_gui_event(&gui).expect("ImageCopiedToClipboard maps to wire");
            assert_eq!(wire.account_epoch(), None);
            match &wire {
                WireEvent::ImageCopiedToClipboard { request_id, error } => {
                    assert_eq!(*request_id, 9);
                    assert_eq!(error.as_deref(), code);
                }
                other => panic!("expected ImageCopiedToClipboard wire, got {other:?}"),
            }
            match wire.into_gui_event() {
                GuiEvent::ImageCopiedToClipboard { request_id, result: back } => {
                    assert_eq!(request_id, 9);
                    assert_eq!(back, result);
                }
                _ => panic!("expected ImageCopiedToClipboard gui"),
            }
        }

        let wire = WireEvent::ImageCopiedToClipboard {
            request_id: 9,
            error: Some("future_code".to_string()),
        };
        match wire.into_gui_event() {
            GuiEvent::ImageCopiedToClipboard {
                request_id: 9,
                result: Err(CopyImageError::Unavailable),
            } => {}
            _ => panic!("expected unknown code to degrade to Unavailable"),
        }
    }

    #[test]
    fn remote_core_wire_conversions_preserve_every_field() {
        assert!(matches!(
            wire_cmd_to_worker(worker_cmd_to_wire(&WorkerCmd::RequestQr).unwrap()),
            Some(WorkerCmd::RequestQr)
        ));
        let login_wire = worker_cmd_to_wire(&WorkerCmd::LoginPassword {
            phone: "0912345678".to_string(),
            pass: "mật khẩu bí mật".to_string(),
        })
        .expect("LoginPassword maps to wire");
        let login_debug = format!("{login_wire:?}");
        assert!(
            !login_debug.contains("0912345678") && !login_debug.contains("mật khẩu bí mật"),
            "LoginPassword Debug must redact credentials: {login_debug}"
        );
        match wire_cmd_to_worker(login_wire) {
            Some(WorkerCmd::LoginPassword { phone, pass }) => {
                assert_eq!(phone, "0912345678");
                assert_eq!(pass, "mật khẩu bí mật");
            }
            _ => panic!("expected LoginPassword worker"),
        }

        let old_msg = ChatMessage {
            id: "m1".to_string(),
            text: "cũ".to_string(),
            ..Default::default()
        };
        let edit_wire = worker_cmd_to_wire(&WorkerCmd::EditMessageCommit {
            to_id: "t1".to_string(),
            is_group: true,
            old_msg: old_msg.clone(),
            new_text: "bản sửa bí mật".to_string(),
        })
        .expect("EditMessageCommit maps to wire");
        assert!(
            !format!("{edit_wire:?}").contains("bản sửa bí mật"),
            "EditMessageCommit Debug must redact the new text"
        );
        match wire_cmd_to_worker(edit_wire) {
            Some(WorkerCmd::EditMessageCommit {
                to_id,
                is_group,
                old_msg: back_msg,
                new_text,
            }) => {
                assert_eq!(to_id, "t1");
                assert!(is_group);
                assert_eq!(back_msg.id, old_msg.id);
                assert_eq!(back_msg.text, old_msg.text);
                assert_eq!(new_text, "bản sửa bí mật");
            }
            _ => panic!("expected EditMessageCommit worker"),
        }

        let save_wire = WireCmd::SaveMedia {
            url: "https://example.invalid/photo.jpg".to_string(),
            file_name: "photo.jpg".to_string(),
            download_dir: "/home/user/Downloads".to_string(),
            cached_path: Some(PathBuf::from("/tmp/cache/photo.jpg")),
            backup_account: "123".to_string(),
            backup_generation: 3,
        };
        let save_worker =
            wire_cmd_to_worker(save_wire.clone()).expect("SaveMedia converts to worker");
        let save_wire =
            worker_cmd_to_wire(&save_worker).expect("SaveMedia maps back to wire");
        match &save_wire {
            WireCmd::SaveMedia {
                url,
                file_name,
                download_dir,
                cached_path,
                backup_account,
                backup_generation,
            } => {
                assert_eq!(url, "https://example.invalid/photo.jpg");
                assert_eq!(file_name, "photo.jpg");
                assert_eq!(download_dir, "/home/user/Downloads");
                assert_eq!(
                    cached_path,
                    &Some(PathBuf::from("/tmp/cache/photo.jpg"))
                );
                assert_eq!(backup_account, "123");
                assert_eq!(*backup_generation, 3);
            }
            other => panic!("expected SaveMedia wire, got {other:?}"),
        }
        match wire_cmd_to_worker(save_wire) {
            Some(WorkerCmd::SaveMedia {
                url,
                file_name,
                download_dir,
                cached_path,
                ..
            }) => {
                assert_eq!(url, "https://example.invalid/photo.jpg");
                assert_eq!(file_name, "photo.jpg");
                assert_eq!(download_dir, "/home/user/Downloads");
                assert_eq!(cached_path, Some(PathBuf::from("/tmp/cache/photo.jpg")));
            }
            _ => panic!("expected SaveMedia worker"),
        }

        let qr_image = eframe::egui::ColorImage::from_rgba_unmultiplied(
            [2, 1],
            &[255, 0, 0, 255, 0, 255, 0, 255],
        );
        let qr_gui = GuiEvent::QrReady {
            qr_login: crate::qr::QrLogin {
                qr_timeout: 180,
                ..Default::default()
            },
            qr_image,
        };
        let qr_wire = WireEvent::from_gui_event(&qr_gui).expect("QrReady maps to wire");
        assert_eq!(qr_wire.account_epoch(), None, "QR events are epoch-less");
        let qr_debug = format!("{qr_wire:?}");
        assert!(
            qr_debug.contains("rgba_len") && !qr_debug.contains("255, 0"),
            "QrReady Debug must bound the image payload: {qr_debug}"
        );
        match qr_wire.into_gui_event() {
            GuiEvent::QrReady {
                qr_login,
                qr_image,
            } => {
                assert_eq!(qr_login.qr_timeout, 180);
                assert_eq!(qr_image.size, [2, 1]);
                assert_eq!(qr_image.pixels.len(), 2);
            }
            _ => panic!("expected QrReady gui"),
        }

        let bad_qr = WireEvent::QrReady {
            qr_image: WireQrImage {
                rgba: vec![1, 2, 3],
                width: 2,
                height: 2,
            },
            qr_timeout: 180,
        };
        assert!(
            matches!(bad_qr.into_gui_event(), GuiEvent::QrFailed(ref e) if e == "Không thể tạo ảnh mã QR từ phản hồi máy chủ"),
            "a corrupt QR image degrades to the worker's failure string"
        );

        let scanned_wire = WireEvent::from_gui_event(&GuiEvent::QrScanned {
            name: "An".to_string(),
        })
        .expect("QrScanned maps to wire");
        assert!(matches!(
            scanned_wire.into_gui_event(),
            GuiEvent::QrScanned { ref name } if name == "An"
        ));
        let failed_wire =
            WireEvent::from_gui_event(&GuiEvent::QrFailed("boom".to_string()))
                .expect("QrFailed maps to wire");
        assert!(matches!(
            failed_wire.into_gui_event(),
            GuiEvent::QrFailed(ref err) if err == "boom"
        ));

        for result in [
            Ok(("photo.jpg".to_string(), "/tmp/photo.jpg".to_string())),
            Err("Không gửi được".to_string()),
        ] {
            let gui = GuiEvent::MediaSaved {
                url: "https://example.invalid/photo.jpg".to_string(),
                result: result.clone(),
            };
            let wire = WireEvent::from_gui_event(&gui).expect("MediaSaved maps to wire");
            assert_eq!(wire.account_epoch(), None, "MediaSaved is epoch-less");
            match wire.into_gui_event() {
                GuiEvent::MediaSaved {
                    url,
                    result: back,
                } => {
                    assert_eq!(url, "https://example.invalid/photo.jpg");
                    assert_eq!(back, result);
                }
                _ => panic!("expected MediaSaved gui"),
            }
        }
    }

    #[test]
    fn remote_action_wire_conversions_preserve_every_field() {
        let msg = ChatMessage {
            id: "m1".to_string(),
            text: "chào".to_string(),
            ts: 100,
            ..Default::default()
        };
        let react_wire = worker_cmd_to_wire(&WorkerCmd::React {
            to_id: "t1".to_string(),
            is_group: false,
            msg: msg.clone(),
            reaction: "❤".to_string(),
        })
        .expect("React maps to wire");
        assert!(
            !format!("{react_wire:?}").contains("chào"),
            "React Debug must redact the message payload"
        );
        match wire_cmd_to_worker(react_wire) {
            Some(WorkerCmd::React {
                to_id,
                is_group,
                msg: back_msg,
                reaction,
            }) => {
                assert_eq!(to_id, "t1");
                assert!(!is_group);
                assert_eq!(back_msg.id, msg.id);
                assert_eq!(back_msg.text, msg.text);
                assert_eq!(reaction, "❤");
            }
            _ => panic!("expected React worker"),
        }

        for make in [
            WorkerCmd::DeleteForMe {
                to_id: "t1".to_string(),
                is_group: true,
                msg: msg.clone(),
            },
            WorkerCmd::RecallMessage {
                to_id: "t1".to_string(),
                is_group: true,
                msg: msg.clone(),
            },
        ] {
            let wire = worker_cmd_to_wire(&make).expect("Delete/Recall maps to wire");
            let back = wire_cmd_to_worker(wire).expect("Delete/Recall converts to worker");
            let (to_id, is_group, back_msg) = match &back {
                WorkerCmd::DeleteForMe {
                    to_id,
                    is_group,
                    msg,
                } => (to_id.clone(), *is_group, msg.clone()),
                WorkerCmd::RecallMessage {
                    to_id,
                    is_group,
                    msg,
                } => (to_id.clone(), *is_group, msg.clone()),
                _ => panic!("expected DeleteForMe/RecallMessage worker"),
            };
            assert_eq!(to_id, "t1");
            assert!(is_group);
            assert_eq!(back_msg.id, msg.id);
            assert_eq!(back_msg.ts, 100);
        }

        let sticker_wire = worker_cmd_to_wire(&WorkerCmd::SendSticker {
            to_id: "t1".to_string(),
            sticker_id: 21,
            cate_id: 4,
            sticker_type: 7,
            is_group: false,
        })
        .expect("SendSticker maps to wire");
        match wire_cmd_to_worker(sticker_wire) {
            Some(WorkerCmd::SendSticker {
                to_id,
                sticker_id,
                cate_id,
                sticker_type,
                is_group,
            }) => {
                assert_eq!(to_id, "t1");
                assert_eq!(sticker_id, 21);
                assert_eq!(cate_id, 4);
                assert_eq!(sticker_type, 7);
                assert!(!is_group);
            }
            _ => panic!("expected SendSticker worker"),
        }

        let search_wire = worker_cmd_to_wire(&WorkerCmd::SearchStickers {
            keyword: "mèo bí mật".to_string(),
        })
        .expect("SearchStickers maps to wire");
        assert!(
            !format!("{search_wire:?}").contains("mèo bí mật"),
            "SearchStickers Debug must redact the keyword"
        );
        match wire_cmd_to_worker(search_wire) {
            Some(WorkerCmd::SearchStickers { keyword }) => {
                assert_eq!(keyword, "mèo bí mật");
            }
            _ => panic!("expected SearchStickers worker"),
        }

        let pin_wire = worker_cmd_to_wire(&WorkerCmd::PinMessage {
            thread_id: "g1".to_string(),
            is_group: true,
            msg: msg.clone(),
            pin: true,
            topic_id: "topic9".to_string(),
        })
        .expect("PinMessage maps to wire");
        match wire_cmd_to_worker(pin_wire) {
            Some(WorkerCmd::PinMessage {
                thread_id,
                is_group,
                msg: back_msg,
                pin,
                topic_id,
            }) => {
                assert_eq!(thread_id, "g1");
                assert!(is_group);
                assert_eq!(back_msg.id, msg.id);
                assert!(pin);
                assert_eq!(topic_id, "topic9");
            }
            _ => panic!("expected PinMessage worker"),
        }

        let download_worker = WorkerCmd::DownloadFile {
            url: "https://example.invalid/doc.pdf".to_string(),
            file_name: "doc.pdf".to_string(),
            download_dir: "/home/user/Downloads".to_string(),
            backup_scope: crate::gui::BackupMediaScope::from_wire("123".to_string(), 3),
        };
        let download_wire =
            worker_cmd_to_wire(&download_worker).expect("DownloadFile maps to wire");
        match wire_cmd_to_worker(download_wire) {
            Some(WorkerCmd::DownloadFile {
                url,
                file_name,
                download_dir,
                backup_scope,
            }) => {
                assert_eq!(url, "https://example.invalid/doc.pdf");
                assert_eq!(file_name, "doc.pdf");
                assert_eq!(download_dir, "/home/user/Downloads");
                assert_eq!(backup_scope.wire_account_id(), "123");
                assert_eq!(backup_scope.wire_generation(), 3);
            }
            _ => panic!("expected DownloadFile worker"),
        }

        let gui_cases: Vec<GuiEvent> = vec![
            GuiEvent::StickerSent {
                client_message_id: "c3".to_string(),
                thread_id: "t1".to_string(),
                msg_id: "m5".to_string(),
                sticker_id: 21,
                cate_id: 4,
                sticker_type: 7,
            },
            GuiEvent::Reacted {
                thread_id: "t1".to_string(),
                msg_id: "m1".to_string(),
                ts: 100,
                reaction: "❤".to_string(),
            },
            GuiEvent::StickerSearchResults {
                keyword: "mèo".to_string(),
                items: vec![crate::chat::StickerItem {
                    sticker_id: 21,
                    cate_id: 4,
                    sticker_type: 7,
                    label: "Mèo".to_string(),
                }],
            },
            GuiEvent::MessagePinResult {
                thread_id: "g1".to_string(),
                msg_id: "m1".to_string(),
                pin: true,
                topic_id: "topic9".to_string(),
                error: Some("lỗi".to_string()),
            },
            GuiEvent::FileDownloaded(Err("hết chỗ".to_string())),
            GuiEvent::ReactionEventsReceived(vec![crate::reactions::ReactionEvent {
                message_id: "m1".to_string(),
                client_message_id: "c1".to_string(),
                thread_id: "t1".to_string(),
                sender_id: "u2".to_string(),
                event_id: "901".to_string(),
                client_event_id: "ce1".to_string(),
                r_type: -1,
                emoji: "❤".to_string(),
                ts: 1234,
                historical: false,
            }]),
            GuiEvent::VanishSettingChanged {
                thread_id: "t1".to_string(),
                duration_sec: 86400,
                started_at_sec: 1_700_000_000,
            },
            GuiEvent::ArchivedChatStatusUpdated {
                uin: "123".to_string(),
                activation_gen: 4,
                enabled: true,
                previous: false,
                op_seq: 2,
                error: Some("lỗi".to_string()),
            },
            GuiEvent::ArchivedThreadUpdated {
                uin: "123".to_string(),
                activation_gen: 4,
                thread_id: "g1".to_string(),
                is_group: true,
                archived: true,
                previous_archived: false,
                op_seq: 3,
                version: 9,
                synced_snapshot: Some((vec![crate::chat::ArchivedChatItem {
                    id: "1".to_string(),
                    item_type: 1,
                }], 9)),
                error: None,
            },
            GuiEvent::GroupLeft {
                uin: "123".to_string(),
                activation_gen: 4,
                group_id: "g1".to_string(),
                success: false,
                error: Some("lỗi".to_string()),
            },
            GuiEvent::ThreadDeleted {
                thread_id: "t1".to_string(),
                is_group: false,
                error: Some("lỗi".to_string()),
            },
        ];
        for gui in gui_cases {
            let wire = WireEvent::from_gui_event(&gui).expect("remote action event maps to wire");
            assert_eq!(wire.account_epoch(), None, "remote action events are epoch-less");
            let expected =
                serde_json::to_value(&wire).expect("original wire serializes");
            let back = wire.into_gui_event();
            let back_wire =
                WireEvent::from_gui_event(&back).expect("converted gui maps back to wire");
            assert_eq!(
                serde_json::to_value(&back_wire).expect("back wire serializes"),
                expected,
                "remote action event survives every conversion direction"
            );
        }
    }

    /// Translate, phone lookup, sticker store/pack and ZInstant fetches
    /// survive every conversion direction (HIGH-3): the wire commands map
    /// worker -> wire -> worker, their terminal events map
    /// GUI -> wire -> GUI, and the phone/translate payloads stay out of
    /// `Debug` output.
    #[test]
    fn pending_fetch_wire_conversions_preserve_every_field() {
        let worker_cases = vec![
            WorkerCmd::TranslateMessage {
                thread_id: "t1".to_string(),
                msg_id: "m1".to_string(),
                text: "xin chào bí mật".to_string(),
                target_lang: "en".to_string(),
                source_lang: "auto".to_string(),
                generation: 3,
            },
            WorkerCmd::LookupPhone {
                phone: "0912345678".to_string(),
            },
            WorkerCmd::FetchStickerStore,
            WorkerCmd::FetchStickerPack {
                cate_id: 4,
                name: "Động vật".to_string(),
            },
            WorkerCmd::FetchZInstantCard {
                msg_id: "m1".to_string(),
                url: "https://example.invalid/card.html".to_string(),
                base_card: crate::chat::OaRichCard {
                    title: Some("Cửa hàng".to_string()),
                    ..Default::default()
                },
            },
        ];
        for worker in &worker_cases {
            let wire = worker_cmd_to_wire(worker).expect("pending fetch maps to wire");
            let back = wire_cmd_to_worker(wire).expect("wire maps back to worker");
            assert_wired_worker_matches(worker, &back);
        }

        let translate_debug = format!(
            "{:?}",
            WireCmd::TranslateMessage {
                thread_id: "t1".to_string(),
                msg_id: "m1".to_string(),
                text: "xin chào bí mật".to_string(),
                target_lang: "en".to_string(),
                source_lang: "auto".to_string(),
                generation: 3,
            }
        );
        assert!(
            !translate_debug.contains("bí mật"),
            "TranslateMessage Debug must redact message text: {translate_debug}"
        );
        let lookup_debug = format!("{:?}", WireCmd::LookupPhone {
            phone: "0912345678".to_string(),
        });
        assert!(
            !lookup_debug.contains("0912345678"),
            "LookupPhone Debug must redact the phone number: {lookup_debug}"
        );
        let zinstant_debug = format!(
            "{:?}",
            WireCmd::FetchZInstantCard {
                msg_id: "m1".to_string(),
                url: "https://example.invalid/card.html".to_string(),
                base_card: crate::chat::OaRichCard::default(),
            }
        );
        assert!(
            !zinstant_debug.contains("example.invalid"),
            "FetchZInstantCard Debug must redact the URL: {zinstant_debug}"
        );

        let profile = crate::chat::PhoneLookupResult {
            user_id: "u1".to_string(),
            display_name: "An".to_string(),
            zalo_name: "An".to_string(),
            phone: "0912345678".to_string(),
            avatar: "a.png".to_string(),
            status: "xin chào".to_string(),
            friendship: crate::chat::FriendshipStatus::Friend,
        };
        assert!(
            !format!("{profile:?}").contains("0912345678"),
            "PhoneLookupResult Debug must redact the phone number"
        );
        let gui_cases = vec![
            GuiEvent::MessageTranslated {
                thread_id: "t1".to_string(),
                msg_id: "m1".to_string(),
                result: Ok("hello".to_string()),
                generation: 3,
            },
            GuiEvent::MessageTranslated {
                thread_id: "t1".to_string(),
                msg_id: "m1".to_string(),
                result: Err("⚠️ Lỗi dịch: hết hạn".to_string()),
                generation: 4,
            },
            GuiEvent::PhoneLookupSuccess(profile),
            GuiEvent::PhoneLookupFailed("không tìm thấy".to_string()),
            GuiEvent::StickerStoreLoaded(vec![crate::chat::StickerPackInfo {
                id: 4,
                name: "Động vật".to_string(),
                total_image: 12,
                icon_url: "https://example.invalid/icon.png".to_string(),
            }]),
            GuiEvent::StickerPackItemsLoaded {
                cate_id: 4,
                name: "Động vật".to_string(),
                items: vec![crate::chat::StickerItem {
                    sticker_id: 21,
                    cate_id: 4,
                    sticker_type: 7,
                    label: "Mèo".to_string(),
                }],
            },
            GuiEvent::ZInstantCardLoaded {
                msg_id: "m1".to_string(),
                card: crate::chat::OaRichCard {
                    title: Some("Cửa hàng".to_string()),
                    ..Default::default()
                },
            },
        ];
        for gui in gui_cases {
            let wire = WireEvent::from_gui_event(&gui).expect("pending fetch event maps to wire");
            assert_eq!(wire.account_epoch(), None, "pending fetch events are epoch-less");
            let expected = serde_json::to_value(&wire).expect("original wire serializes");
            let back = wire.into_gui_event();
            let back_wire =
                WireEvent::from_gui_event(&back).expect("converted gui maps back to wire");
            assert_eq!(
                serde_json::to_value(&back_wire).expect("back wire serializes"),
                expected,
                "pending fetch event survives every conversion direction"
            );
        }
    }

    /// Field-wise check that the worker -> wire -> worker round trip of one
    /// pending-fetch command kept every field (`WorkerCmd` carries no
    /// `PartialEq`, so this matches per variant like the sibling tests).
    fn assert_wired_worker_matches(expected: &WorkerCmd, back: &WorkerCmd) {
        match (expected, back) {
            (
                WorkerCmd::TranslateMessage {
                    thread_id,
                    msg_id,
                    text,
                    target_lang,
                    source_lang,
                    generation,
                },
                WorkerCmd::TranslateMessage {
                    thread_id: b_thread,
                    msg_id: b_msg,
                    text: b_text,
                    target_lang: b_target,
                    source_lang: b_source,
                    generation: b_generation,
                },
            ) => {
                assert_eq!(thread_id, b_thread);
                assert_eq!(msg_id, b_msg);
                assert_eq!(text, b_text);
                assert_eq!(target_lang, b_target);
                assert_eq!(source_lang, b_source);
                assert_eq!(generation, b_generation);
            }
            (WorkerCmd::LookupPhone { phone }, WorkerCmd::LookupPhone { phone: b_phone }) => {
                assert_eq!(phone, b_phone);
            }
            (WorkerCmd::FetchStickerStore, WorkerCmd::FetchStickerStore) => {}
            (
                WorkerCmd::FetchStickerPack { cate_id, name },
                WorkerCmd::FetchStickerPack {
                    cate_id: b_cate,
                    name: b_name,
                },
            ) => {
                assert_eq!(cate_id, b_cate);
                assert_eq!(name, b_name);
            }
            (
                WorkerCmd::FetchZInstantCard {
                    msg_id,
                    url,
                    base_card,
                },
                WorkerCmd::FetchZInstantCard {
                    msg_id: b_msg,
                    url: b_url,
                    base_card: b_card,
                },
            ) => {
                assert_eq!(msg_id, b_msg);
                assert_eq!(url, b_url);
                assert_eq!(base_card, b_card);
            }
            _ => panic!("pending fetch round trip changed the variant"),
        }
    }

    #[test]
    fn mute_events_received_wire_conversion_preserves_every_field() {
        let gui = GuiEvent::MuteEventsReceived {
            account: "123".to_string(),
            epoch: 4,
            events: vec![crate::chat::MuteControlEvent {
                thread_id: "g1".to_string(),
                is_group: true,
                muted: true,
                muted_until: Some(1_700_000_100),
                settings_until: Some(-1),
            }],
        };
        let wire = WireEvent::from_gui_event(&gui).expect("MuteEventsReceived maps to wire");
        assert_eq!(
            wire.account_epoch(),
            Some(("123".to_string(), 4)),
            "mute events carry the account generation like their snapshot sibling"
        );
        let expected = serde_json::to_value(&wire).expect("original wire serializes");
        let back = wire.into_gui_event();
        let back_wire = WireEvent::from_gui_event(&back).expect("converted gui maps back to wire");
        assert_eq!(
            serde_json::to_value(&back_wire).expect("back wire serializes"),
            expected,
            "mute events survive every conversion direction"
        );
    }

    #[test]
    fn thread_state_wire_conversions_preserve_every_field() {
        let workers = [
            WorkerCmd::MuteThread {
                thread_id: "t1".to_string(),
                is_group: false,
                duration_sec: -1,
                mute: true,
            },
            WorkerCmd::SetSplitPriorityInbox {
                uin: "123".to_string(),
                activation_gen: 4,
                enabled: true,
                previous: false,
                op_seq: 2,
            },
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
            WorkerCmd::SetThreadVanish {
                thread_id: "t1".to_string(),
                duration_sec: 86400,
            },
            WorkerCmd::DeleteThread {
                thread_id: "t1".to_string(),
                is_group: false,
                last_cli_msg_id: "c9".to_string(),
            },
            WorkerCmd::LeaveGroup {
                uin: "123".to_string(),
                activation_gen: 4,
                group_id: "g1".to_string(),
                silent: true,
            },
        ];
        for worker in &workers {
            let wire = worker_cmd_to_wire(worker).expect("thread-state cmd maps to wire");
            let back = wire_cmd_to_worker(wire).expect("thread-state wire maps back");
            match (worker, &back) {
                (
                    WorkerCmd::MuteThread {
                        thread_id: a,
                        is_group: ag,
                        duration_sec: ad,
                        mute: am,
                    },
                    WorkerCmd::MuteThread {
                        thread_id: b,
                        is_group: bg,
                        duration_sec: bd,
                        mute: bm,
                    },
                ) => {
                    assert_eq!((a, ag, ad, am), (b, bg, bd, bm));
                }
                (
                    WorkerCmd::SetSplitPriorityInbox {
                        uin: au,
                        activation_gen: agen,
                        enabled: ae,
                        previous: ap,
                        op_seq: aop,
                    },
                    WorkerCmd::SetSplitPriorityInbox {
                        uin: bu,
                        activation_gen: bgen,
                        enabled: be,
                        previous: bp,
                        op_seq: bop,
                    },
                ) => {
                    assert_eq!((au, agen, ae, ap, aop), (bu, bgen, be, bp, bop));
                }
                (
                    WorkerCmd::UpdateArchivedThread {
                        uin: au,
                        activation_gen: agen,
                        thread_id: at,
                        is_group: ag,
                        archive: aar,
                        previous_archived: apr,
                        version: av,
                        op_seq: aop,
                    },
                    WorkerCmd::UpdateArchivedThread {
                        uin: bu,
                        activation_gen: bgen,
                        thread_id: bt,
                        is_group: bg,
                        archive: bar,
                        previous_archived: bpr,
                        version: bv,
                        op_seq: bop,
                    },
                ) => {
                    assert_eq!(
                        (au, agen, at, ag, aar, apr, av, aop),
                        (bu, bgen, bt, bg, bar, bpr, bv, bop)
                    );
                }
                (
                    WorkerCmd::SetThreadVanish {
                        thread_id: at,
                        duration_sec: ad,
                    },
                    WorkerCmd::SetThreadVanish {
                        thread_id: bt,
                        duration_sec: bd,
                    },
                ) => {
                    assert_eq!((at, ad), (bt, bd));
                }
                (
                    WorkerCmd::DeleteThread {
                        thread_id: at,
                        is_group: ag,
                        last_cli_msg_id: al,
                    },
                    WorkerCmd::DeleteThread {
                        thread_id: bt,
                        is_group: bg,
                        last_cli_msg_id: bl,
                    },
                ) => {
                    assert_eq!((at, ag, al), (bt, bg, bl));
                }
                (
                    WorkerCmd::LeaveGroup {
                        uin: au,
                        activation_gen: agen,
                        group_id: agid,
                        silent: asil,
                    },
                    WorkerCmd::LeaveGroup {
                        uin: bu,
                        activation_gen: bgen,
                        group_id: bgid,
                        silent: bsil,
                    },
                ) => {
                    assert_eq!((au, agen, agid, asil), (bu, bgen, bgid, bsil));
                }
                _ => panic!("thread-state wire did not map back to the same worker command"),
            }
        }
    }

    #[test]
    fn poll_wire_conversions_preserve_every_field() {
        let draft = crate::poll::PollCreateDraft {
            question: "Ăn gì?".to_string(),
            options: vec!["Phở".to_string(), "Cơm".to_string()],
            allow_multi_choices: true,
            allow_add_new_option: false,
            is_anonymous: true,
            is_hide_vote_preview: true,
            expired_time: 1_700_000_000_000,
        };
        let workers = [
            WorkerCmd::FetchPoll {
                poll_id: "p1".to_string(),
            },
            WorkerCmd::VotePoll {
                poll_id: "p1".to_string(),
                option_ids: vec![11, 12],
            },
            WorkerCmd::CreatePoll {
                thread_id: "g1".to_string(),
                draft: draft.clone(),
            },
            WorkerCmd::SharePoll {
                poll_id: "p1".to_string(),
            },
            WorkerCmd::LockPoll {
                poll_id: "p1".to_string(),
            },
            WorkerCmd::AddPollOption {
                poll_id: "p1".to_string(),
                content: "Bún".to_string(),
                voted_option_ids: vec![11],
            },
        ];
        for worker in &workers {
            let wire = worker_cmd_to_wire(worker).expect("poll cmd maps to wire");
            let back = wire_cmd_to_worker(wire).expect("poll wire maps back");
            match (worker, &back) {
                (
                    WorkerCmd::FetchPoll { poll_id: a },
                    WorkerCmd::FetchPoll { poll_id: b },
                ) => assert_eq!(a, b),
                (
                    WorkerCmd::VotePoll {
                        poll_id: a,
                        option_ids: x,
                    },
                    WorkerCmd::VotePoll {
                        poll_id: b,
                        option_ids: y,
                    },
                ) => {
                    assert_eq!(a, b);
                    assert_eq!(x, y);
                }
                (
                    WorkerCmd::CreatePoll {
                        thread_id: a,
                        draft: x,
                    },
                    WorkerCmd::CreatePoll {
                        thread_id: b,
                        draft: y,
                    },
                ) => {
                    assert_eq!(a, b);
                    assert_eq!(x, y);
                }
                (
                    WorkerCmd::SharePoll { poll_id: a },
                    WorkerCmd::SharePoll { poll_id: b },
                ) => assert_eq!(a, b),
                (
                    WorkerCmd::LockPoll { poll_id: a },
                    WorkerCmd::LockPoll { poll_id: b },
                ) => assert_eq!(a, b),
                (
                    WorkerCmd::AddPollOption {
                        poll_id: a,
                        content: x,
                        voted_option_ids: p,
                    },
                    WorkerCmd::AddPollOption {
                        poll_id: b,
                        content: y,
                        voted_option_ids: q,
                    },
                ) => {
                    assert_eq!(a, b);
                    assert_eq!(x, y);
                    assert_eq!(p, q);
                }
                _ => panic!("poll worker variant changed across the wire"),
            }
        }
        assert!(matches!(
            worker_cmd_to_wire(&workers[2]),
            Some(WireCmd::CreatePoll { .. })
        ));

        let detail = sample_poll_detail();
        let guis = [
            GuiEvent::PollDetailLoaded {
                poll_id: "p1".to_string(),
                result: Ok(detail.clone()),
            },
            GuiEvent::PollDetailLoaded {
                poll_id: "p1".to_string(),
                result: Err("lỗi mạng".to_string()),
            },
            GuiEvent::PollVoted {
                poll_id: "p1".to_string(),
                result: Ok(detail.options.clone()),
            },
            GuiEvent::PollVoted {
                poll_id: "p1".to_string(),
                result: Err("đã đóng".to_string()),
            },
            GuiEvent::PollCreated {
                thread_id: "g1".to_string(),
                result: Ok(detail.clone()),
            },
            GuiEvent::PollCreated {
                thread_id: "g1".to_string(),
                result: Err("nhóm sai".to_string()),
            },
            GuiEvent::PollShared {
                poll_id: "p1".to_string(),
                result: Ok(()),
            },
            GuiEvent::PollShared {
                poll_id: "p1".to_string(),
                result: Err("lỗi".to_string()),
            },
            GuiEvent::PollLocked {
                poll_id: "p1".to_string(),
                result: Ok(()),
            },
            GuiEvent::PollLocked {
                poll_id: "p1".to_string(),
                result: Err("lỗi".to_string()),
            },
            GuiEvent::PollOptionAdded {
                poll_id: "p1".to_string(),
                result: Ok(()),
            },
            GuiEvent::PollOptionAdded {
                poll_id: "p1".to_string(),
                result: Err("lỗi".to_string()),
            },
        ];
        for (index, gui) in guis.iter().enumerate() {
            {
                let wire =
                    WireEvent::from_gui_event(gui).expect("poll event maps to wire");
                assert_eq!(wire.account_epoch(), None, "poll events are epoch-less");
                let back = wire.into_gui_event();
                match (gui, &back) {
                    (
                        GuiEvent::PollDetailLoaded {
                            poll_id: a,
                            result: x,
                        },
                        GuiEvent::PollDetailLoaded {
                            poll_id: b,
                            result: y,
                        },
                    ) => {
                        assert_eq!(a, b, "index {index}");
                        assert_eq!(x, y, "index {index}");
                    }
                    (
                        GuiEvent::PollVoted {
                            poll_id: a,
                            result: x,
                        },
                        GuiEvent::PollVoted {
                            poll_id: b,
                            result: y,
                        },
                    ) => {
                        assert_eq!(a, b, "index {index}");
                        assert_eq!(x, y, "index {index}");
                    }
                    (
                        GuiEvent::PollCreated {
                            thread_id: a,
                            result: x,
                        },
                        GuiEvent::PollCreated {
                            thread_id: b,
                            result: y,
                        },
                    ) => {
                        assert_eq!(a, b, "index {index}");
                        assert_eq!(x, y, "index {index}");
                    }
                    (
                        GuiEvent::PollShared {
                            poll_id: a,
                            result: x,
                        },
                        GuiEvent::PollShared {
                            poll_id: b,
                            result: y,
                        },
                    ) => {
                        assert_eq!(a, b, "index {index}");
                        assert_eq!(x, y, "index {index}");
                    }
                    (
                        GuiEvent::PollLocked {
                            poll_id: a,
                            result: x,
                        },
                        GuiEvent::PollLocked {
                            poll_id: b,
                            result: y,
                        },
                    ) => {
                        assert_eq!(a, b, "index {index}");
                        assert_eq!(x, y, "index {index}");
                    }
                    (
                        GuiEvent::PollOptionAdded {
                            poll_id: a,
                            result: x,
                        },
                        GuiEvent::PollOptionAdded {
                            poll_id: b,
                            result: y,
                        },
                    ) => {
                        assert_eq!(a, b, "index {index}");
                        assert_eq!(x, y, "index {index}");
                    }
                    _ => panic!("poll gui variant changed across the wire at {index}"),
                }
            }
        }
        let owned_gui = GuiEvent::PollDetailLoaded {
            poll_id: "p1".to_string(),
            result: Ok(detail.clone()),
        };
        match WireEvent::from_gui_event_owned(owned_gui)
            .expect("poll event maps owned")
            .into_gui_event()
        {
            GuiEvent::PollDetailLoaded {
                poll_id,
                result: Ok(back),
            } => {
                assert_eq!(poll_id, "p1");
                assert_eq!(back, detail);
            }
            _ => panic!("owned poll event changed variant"),
        }
    }

    fn sample_gif_item() -> crate::chat::GifItem {
        crate::chat::GifItem {
            id: "abc123".to_string(),
            thumb: "https://media.giphy.com/n.gif".to_string(),
            href: "https://media.giphy.com/o.gif".to_string(),
            width: 480,
            height: 270,
            preview_url: Some("https://media.giphy.com/p.gif".to_string()),
            hd_url: None,
        }
    }

    #[test]
    fn gif_worker_commands_roundtrip_the_wire() {
        let send = WorkerCmd::SendGif {
            to_id: "t1".to_string(),
            gif: sample_gif_item(),
            is_group: true,
            client_message_id: "c9".to_string(),
        };
        let wire = worker_cmd_to_wire(&send).expect("SendGif is allowlisted");
        let back = wire_cmd_to_worker(wire).expect("SendGif maps back");
        assert!(matches!(
            back,
            WorkerCmd::SendGif { ref to_id, ref gif, is_group: true, ref client_message_id }
                if to_id == "t1" && gif.id == "abc123" && gif.width == 480 && client_message_id == "c9"
        ));

        let search = WorkerCmd::SearchGifs {
            keyword: "mèo".to_string(),
            offset: 48,
        };
        let wire = worker_cmd_to_wire(&search).expect("SearchGifs is allowlisted");
        let back = wire_cmd_to_worker(wire).expect("SearchGifs maps back");
        assert!(matches!(
            back,
            WorkerCmd::SearchGifs { ref keyword, offset: 48 } if keyword == "mèo"
        ));

        let trending = WorkerCmd::FetchGifTrending { offset: 24 };
        let wire = worker_cmd_to_wire(&trending).expect("FetchGifTrending is allowlisted");
        let back = wire_cmd_to_worker(wire).expect("FetchGifTrending maps back");
        assert!(matches!(back, WorkerCmd::FetchGifTrending { offset: 24 }));
    }

    fn sample_poll_detail() -> crate::poll::PollDetail {
        crate::poll::PollDetail {
            poll_id: "p1".to_string(),
            question: "Ăn gì?".to_string(),
            creator: "u1".to_string(),
            options: vec![crate::poll::PollOption {
                id: 11,
                content: "Phở".to_string(),
                votes: 3,
                voted: true,
                voters: vec!["u1".to_string()],
            }],
            joined: true,
            closed: false,
            allow_multi_choices: false,
            allow_add_new_option: true,
            is_anonymous: false,
            is_hide_vote_preview: false,
            group_id: "g1".to_string(),
            poll_type: 0,
            expired_time: 0,
            num_vote: Some(3),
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
            WireEvent::RosterUpdated {
                account: "123".to_string(),
                epoch: 4,
                added_friends: vec!["u2".to_string()],
                removed_friends: vec!["u3".to_string()],
                added_groups: vec!["g1".to_string()],
                removed_groups: vec!["g2".to_string()],
            },
            WireEvent::MuteSnapshotSynced {
                account: "123".to_string(),
                epoch: 4,
                mute_map: [("t1".to_string(), -1)].into_iter().collect(),
            },
            WireEvent::MuteEventsReceived {
                account: "123".to_string(),
                epoch: 4,
                events: vec![crate::chat::MuteControlEvent {
                    thread_id: "g1".to_string(),
                    is_group: true,
                    muted: true,
                    muted_until: Some(1_700_000_100),
                    settings_until: Some(-1),
                }],
            },
            WireEvent::HistoryThreadsLoaded {
                threads: vec![sample_thread("t2")],
                account_uin: "123".to_string(),
                epoch: 4,
                user_initiated: true,
                window_edge_ts: Some(1_700_000_000_000),
            },
            WireEvent::LocalHistoryLoaded {
                request: LocalHistoryRequest::new("123", "t1", 4, 1),
                thread: Some(Box::new(sample_thread("t1"))),
            },
            WireEvent::LoginSuccess {
                name: "An".to_string(),
                uin: "123".to_string(),
                avatar: Some("a.png".to_string()),
            },
            WireEvent::LoginFailed("sai".to_string()),
            WireEvent::AccountSwitchFailed("không tìm thấy phiên".to_string()),
            WireEvent::SessionExpired("hết hạn".to_string()),
            WireEvent::SessionUnreachable("không tới được".to_string()),
            WireEvent::LoggedOut,
            WireEvent::MessageSent {
                client_message_id: "c1".to_string(),
                thread_id: "t1".to_string(),
                text: "chào".to_string(),
                msg_id: "m1".to_string(),
            },
            WireEvent::GifSent {
                client_message_id: "c2".to_string(),
                thread_id: "t1".to_string(),
                msg_id: "m9".to_string(),
                gif_id: "abc123".to_string(),
                gif: sample_gif_item(),
            },
            WireEvent::GifSearchResults {
                keyword: "mèo".to_string(),
                offset: 48,
                items: vec![sample_gif_item()],
            },
            WireEvent::GifTrendingLoaded {
                offset: 24,
                items: vec![sample_gif_item()],
            },
            WireEvent::AttachmentSent {
                thread_id: "t1".to_string(),
                msg: Box::new(ChatMessage {
                    id: "m2".to_string(),
                    text: "ảnh".to_string(),
                    ..Default::default()
                }),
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
            WireEvent::VanishExpired {
                thread_id: "t1".to_string(),
                expired_ids: vec!["m1".to_string(), "m2".to_string()],
            },
            WireEvent::ReminderDue(vec![ReminderItem {
                id: 1,
                thread_id: "t1".to_string(),
                msg_id: "m1".to_string(),
                due_at: 1_700_000_000,
                text_preview: "nhắc lại".to_string(),
                created_at: 1_699_999_000,
            }]),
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
            WireEvent::Toast("thông báo".to_string()),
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
                show_share_screen_btn: true,
            },
            WireEvent::CallScreenShareChanged {
                sharing: true,
                self_sharing: false,
                sharer_uid: "u1".to_string(),
                sharer_name: "Bình".to_string(),
                show_share_screen_btn: true,
                cam_enabled: true,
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
            WireEvent::DownloadProgress {
                id: 7,
                name: "video.mp4".to_string(),
                downloaded: 2048,
                total: Some(4096),
                percent: Some(50),
            },
            WireEvent::DownloadFinished {
                id: 7,
                outcome: WireDownloadOutcome::Saved {
                    file_name: "video.mp4".to_string(),
                    path: "/home/user/Downloads/video.mp4".to_string(),
                },
            },
            WireEvent::ThreadMediaPageLoaded {
                request_seq: 7,
                thread_id: "t1".to_string(),
                category: crate::store::ThreadMediaCategory::PhotosVideos,
                page: Ok(crate::store::ThreadMediaPage {
                    category: crate::store::ThreadMediaCategory::PhotosVideos,
                    rows: vec![crate::store::ThreadMediaRow::default()],
                    next_cursor: Some("1000|m1".to_string()),
                    has_more: true,
                }),
            },
            WireEvent::DocPreviewReady {
                msg_id: "m1".to_string(),
                text: "nội dung".to_string(),
                thumb: Some((vec![255, 0, 0, 255], 1, 1)),
                total_pages: 3,
                failed_pages: vec![2],
                pages: vec![(0, vec![0, 255, 0, 255], 1, 1, vec![137, 80, 78, 71])],
            },
            WireEvent::DocPreviewFailed {
                msg_id: "m1".to_string(),
                err: "lỗi tải".to_string(),
            },
            WireEvent::ClipboardImageReady {
                path: Some(PathBuf::from("/tmp/clipboard_1.png")),
                width: 640,
                height: 480,
            },
            WireEvent::ImageCopiedToClipboard {
                request_id: 9,
                error: Some("too_large".to_string()),
            },
            WireEvent::UploadProgress {
                progress: crate::media::UploadBatchProgress {
                    files: vec![crate::media::UploadFileProgress {
                        path: std::path::PathBuf::from("/tmp/ảnh.png"),
                        index: 0,
                        total_files: 1,
                        done_chunks: 1,
                        total_chunks: 2,
                        done_bytes: 512,
                        total_bytes: 1024,
                        state: crate::media::UploadFileState::Uploading,
                    }],
                    active: true,
                },
            },
            WireEvent::AttachmentsPrepared {
                items: vec![WirePreparedAttachment {
                    path: PathBuf::from("/tmp/ảnh.png"),
                    dims: Some((640, 480)),
                    preview: None,
                }],
                truncated: 1,
                rejections: vec![WireRejectedAttachment {
                    path: PathBuf::from("/tmp/rỗng.bin"),
                    reason: "tệp rỗng (0 byte)".to_string(),
                }],
            },
            WireEvent::ForwardFinished {
                target_name: "Bình".to_string(),
                error: Some("server error 429".to_string()),
                sent: 1,
                total: 2,
            },
            WireEvent::DraftRestored {
                account: "123".to_string(),
                thread_id: "t1".to_string(),
                text: "nháp".to_string(),
                reply_ref: "m9".to_string(),
            },
            WireEvent::MessageStarred {
                uin: "123".to_string(),
                epoch: 3,
                thread_id: "t1".to_string(),
                msg_id: "m9".to_string(),
                starred: true,
                error: None,
            },
            WireEvent::ThreadSearchResults {
                thread_id: "t1".to_string(),
                query: "chào".to_string(),
                request_id: 7,
                match_ids: vec!["m1".to_string(), "m2".to_string()],
                truncated: false,
                error: None,
            },
            WireEvent::ProxyUpdated {
                proxy_url: Some(RedactedProxyUrl("http://proxy.invalid:8080".to_string())),
                error: None,
            },
            WireEvent::PollDetailLoaded {
                poll_id: "p1".to_string(),
                result: Ok(sample_poll_detail()),
            },
            WireEvent::PollVoted {
                poll_id: "p1".to_string(),
                result: Ok(sample_poll_detail().options.clone()),
            },
            WireEvent::PollCreated {
                thread_id: "g1".to_string(),
                result: Ok(sample_poll_detail()),
            },
            WireEvent::PollShared {
                poll_id: "p1".to_string(),
                result: Ok(()),
            },
            WireEvent::PollLocked {
                poll_id: "p1".to_string(),
                result: Err("không đóng được".to_string()),
            },
            WireEvent::PollOptionAdded {
                poll_id: "p1".to_string(),
                result: Ok(()),
            },
            WireEvent::QrReady {
                qr_image: WireQrImage {
                    rgba: vec![255, 0, 0, 255],
                    width: 1,
                    height: 1,
                },
                qr_timeout: 180,
            },
            WireEvent::QrScanned {
                name: "An".to_string(),
            },
            WireEvent::QrFailed("hết hạn".to_string()),
            WireEvent::MediaSaved {
                url: "https://example.invalid/photo.jpg".to_string(),
                result: Ok((
                    "photo.jpg".to_string(),
                    "/home/user/Downloads/photo.jpg".to_string(),
                )),
            },
            WireEvent::StickerImageReady {
                key: "stk_1_2".to_string(),
                image: WireDecodedImage {
                    width: 1,
                    height: 1,
                    rgba_b64: WireImageRgbaB64(B64.encode([255, 0, 0, 255])),
                },
            },
            WireEvent::StickerImageFailed {
                key: "stk_1_2".to_string(),
                permanent: true,
            },
            WireEvent::BackupImageFetched {
                account_id: "123".to_string(),
                generation: 3,
                key: "thumb_backup_3_x".to_string(),
                image: Some(WireDecodedImage {
                    width: 1,
                    height: 1,
                    rgba_b64: WireImageRgbaB64(B64.encode([0, 255, 0, 255])),
                }),
                error: None,
            },
            WireEvent::MapImageReady {
                key: "map_1".to_string(),
                image: WireDecodedImage {
                    width: 1,
                    height: 1,
                    rgba_b64: WireImageRgbaB64(B64.encode([0, 0, 255, 255])),
                },
            },
            WireEvent::MapImageFailed {
                key: "map_1".to_string(),
                error: "mất kết nối".to_string(),
            },
            WireEvent::MediaPageLoaded {
                request_id: 42,
                rows: vec![crate::store::StoredMessage {
                    msg_id: "m1".to_string(),
                    thread_id: "t1".to_string(),
                    sender_id: "u1".to_string(),
                    sender_name: "An".to_string(),
                    text: "ảnh".to_string(),
                    msg_type: "photo".to_string(),
                    ts: 100,
                    is_outgoing: false,
                    raw_json: "{}".to_string(),
                }],
                has_more: true,
                error: None,
            },
            WireEvent::StickerSent {
                client_message_id: "c3".to_string(),
                thread_id: "t1".to_string(),
                msg_id: "m5".to_string(),
                sticker_id: 21,
                cate_id: 4,
                sticker_type: 7,
            },
            WireEvent::Reacted {
                thread_id: "t1".to_string(),
                msg_id: "m1".to_string(),
                ts: 100,
                reaction: "❤".to_string(),
            },
            WireEvent::StickerSearchResults {
                keyword: "mèo".to_string(),
                items: vec![crate::chat::StickerItem {
                    sticker_id: 21,
                    cate_id: 4,
                    sticker_type: 7,
                    label: "Mèo".to_string(),
                }],
            },
            WireEvent::MessagePinResult {
                thread_id: "g1".to_string(),
                msg_id: "m1".to_string(),
                pin: true,
                topic_id: "topic9".to_string(),
                error: None,
            },
            WireEvent::FileDownloaded {
                result: Ok((
                    "doc.pdf".to_string(),
                    "/home/user/Downloads/doc.pdf".to_string(),
                )),
            },
            WireEvent::MessageTranslated {
                thread_id: "t1".to_string(),
                msg_id: "m1".to_string(),
                result: Ok("hello".to_string()),
                generation: 3,
            },
            WireEvent::PhoneLookupSuccess(crate::chat::PhoneLookupResult {
                user_id: "u1".to_string(),
                display_name: "An".to_string(),
                zalo_name: "An".to_string(),
                phone: "0912345678".to_string(),
                avatar: String::new(),
                status: String::new(),
                friendship: crate::chat::FriendshipStatus::Unknown,
            }),
            WireEvent::PhoneLookupFailed("không tìm thấy".to_string()),
            WireEvent::StickerStoreLoaded(vec![crate::chat::StickerPackInfo {
                id: 4,
                name: "Động vật".to_string(),
                total_image: 12,
                icon_url: "https://example.invalid/icon.png".to_string(),
            }]),
            WireEvent::StickerPackItemsLoaded {
                cate_id: 4,
                name: "Động vật".to_string(),
                items: vec![crate::chat::StickerItem {
                    sticker_id: 21,
                    cate_id: 4,
                    sticker_type: 7,
                    label: "mèo".to_string(),
                }],
            },
            WireEvent::ZInstantCardLoaded {
                msg_id: "m1".to_string(),
                card: crate::chat::OaRichCard {
                    title: Some("Cửa hàng".to_string()),
                    ..Default::default()
                },
            },
            WireEvent::ReactionEventsReceived(vec![crate::reactions::ReactionEvent {
                message_id: "m1".to_string(),
                client_message_id: "c1".to_string(),
                thread_id: "t1".to_string(),
                sender_id: "u2".to_string(),
                event_id: "901".to_string(),
                client_event_id: "ce1".to_string(),
                r_type: 1,
                emoji: "❤".to_string(),
                ts: 1234,
                historical: false,
            }]),
            WireEvent::VanishSettingChanged {
                thread_id: "t1".to_string(),
                duration_sec: 86400,
                started_at_sec: 1_700_000_000,
            },
            WireEvent::ArchivedChatStatusUpdated {
                uin: "123".to_string(),
                activation_gen: 4,
                enabled: true,
                previous: false,
                op_seq: 2,
                error: None,
            },
            WireEvent::ArchivedThreadUpdated {
                uin: "123".to_string(),
                activation_gen: 4,
                thread_id: "g1".to_string(),
                is_group: true,
                archived: true,
                previous_archived: false,
                op_seq: 3,
                version: 9,
                synced_snapshot: Some((vec![crate::chat::ArchivedChatItem {
                    id: "1".to_string(),
                    item_type: 1,
                }], 9)),
                error: None,
            },
            WireEvent::GroupLeft {
                uin: "123".to_string(),
                activation_gen: 4,
                group_id: "g1".to_string(),
                success: true,
                error: None,
            },
            WireEvent::ThreadDeleted {
                thread_id: "t1".to_string(),
                is_group: false,
                error: None,
            },
            WireEvent::SocialProfileLoaded {
                result: Ok(crate::feed::SocialUserProfile {
                    uid: "u1".to_string(),
                    username: "an".to_string(),
                    display_name: "An".to_string(),
                    zalo_name: "An".to_string(),
                    avatar_url: "a.png".to_string(),
                    cover_url: "c.png".to_string(),
                    gender: 0,
                    sdob: "1990-01-01".to_string(),
                    status: "chào".to_string(),
                    is_friend: true,
                    last_action_time: Some(1_700_000_000),
                }),
            },
            WireEvent::SocialAvatarsLoaded {
                result: Ok(vec![crate::feed::FeedMedia {
                    photo_id: "p1".to_string(),
                    media_type: "image".to_string(),
                    url: "https://img.invalid/1.jpg".to_string(),
                    thumbnail: "https://img.invalid/1t.jpg".to_string(),
                    width: 640,
                    height: 480,
                }]),
            },
            WireEvent::SocialTimelineLoaded {
                result: Ok((
                    vec![crate::feed::SocialUserProfile {
                        uid: "u1".to_string(),
                        username: "an".to_string(),
                        display_name: "An".to_string(),
                        zalo_name: "An".to_string(),
                        avatar_url: "a.png".to_string(),
                        cover_url: "c.png".to_string(),
                        gender: 0,
                        sdob: String::new(),
                        status: String::new(),
                        is_friend: true,
                        last_action_time: None,
                    }],
                    vec![crate::feed::FeedItem {
                        feed_id: "f1".to_string(),
                        author: crate::feed::FeedAuthor {
                            uid: "u1".to_string(),
                            display_name: "An".to_string(),
                            avatar_url: "a.png".to_string(),
                        },
                        date_str: "hôm nay".to_string(),
                        content: "xin chào".to_string(),
                        status_badge: None,
                        media_list: vec![],
                        reaction: crate::feed::FeedReaction {
                            like_count: 2,
                            comment_count: 1,
                            is_liked: false,
                            top_reactions: vec!["like".to_string()],
                        },
                        comments: vec![crate::feed::FeedComment {
                            comment_id: "c1".to_string(),
                            author_name: "Bình".to_string(),
                            author_uid: "u2".to_string(),
                            content: "hay quá".to_string(),
                            timestamp_str: "1 phút".to_string(),
                        }],
                        timestamp_ms: 1_700_000_000_000,
                    }],
                )),
            },
            WireEvent::QuoteSent {
                client_message_id: "c7".to_string(),
                thread_id: "t1".to_string(),
                text: "trả lời".to_string(),
                msg_id: "m8".to_string(),
                quoted: ChatMessage {
                    id: "m1".to_string(),
                    text: "gốc".to_string(),
                    ..Default::default()
                },
            },
            WireEvent::ContactCardSent {
                client_message_id: "c8".to_string(),
                thread_id: "t1".to_string(),
                msg_id: "m9".to_string(),
                contact_uid: "u9".to_string(),
            },
            WireEvent::GroupMembersLoaded {
                group_id: "g1".to_string(),
                members: vec![crate::chat::SidebarMember {
                    id: "u1".to_string(),
                    name: "An".to_string(),
                    avatar: Some("a.png".to_string()),
                    role: "member".to_string(),
                }],
            },
            WireEvent::FriendStatusChecked {
                user_id: "u1".to_string(),
                status: crate::chat::FriendshipStatus::Friend,
                online: Some((true, "5 phút".to_string())),
                is_oa: false,
            },
            WireEvent::BoardPinsUpdated {
                thread_id: "t1".to_string(),
                topics: vec![crate::chat::BoardTopic {
                    id: "b1".to_string(),
                    msg_ids: vec!["m1".to_string()],
                }],
                error: None,
            },
            WireEvent::LinkPreviewReady(crate::chat::LinkMetadata {
                url: "https://example.invalid/a".to_string(),
                title: "Ví dụ".to_string(),
                desc: String::new(),
                thumb: String::new(),
                src: String::new(),
            }),
            WireEvent::ComposerStickerSuggestions {
                keyword: "mèo".to_string(),
                items: vec![crate::chat::StickerItem {
                    sticker_id: 1,
                    cate_id: 2,
                    sticker_type: 1,
                    label: "mèo".to_string(),
                }],
            },
            WireEvent::StickerSuggestKeywordsLoaded(vec!["mèo".to_string()]),
            WireEvent::ArchivedChatStatusSynced {
                uin: "123".to_string(),
                activation_gen: 4,
                enabled: true,
            },
            WireEvent::ArchivedChatListSynced {
                uin: "123".to_string(),
                activation_gen: 4,
                items: Some(vec![crate::chat::ArchivedChatItem {
                    id: "1".to_string(),
                    item_type: 1,
                }]),
                version: 9,
            },
            WireEvent::ScheduledListUpdated,
        ]
    }

    fn all_wire_cmds() -> Vec<WireCmd> {
        vec![
            WireCmd::RefreshThreads { manual: true },
            WireCmd::LoadLocalHistory {
                request: LocalHistoryRequest::new("123", "t1", 4, 1),
            },
            WireCmd::SearchThreadMessages {
                thread_id: "t1".to_string(),
                query: "chào".to_string(),
                request_id: 7,
            },
            WireCmd::LoadGroupHistory {
                group_id: "g1".to_string(),
                is_group: true,
                have: 300,
                user_initiated: true,
            },
            WireCmd::LoadThreadMediaPage {
                thread_id: "t1".to_string(),
                category: crate::store::ThreadMediaCategory::PhotosVideos,
                cursor: Some("1000|m1".to_string()),
                limit: 30,
                request_seq: 7,
            },
            WireCmd::SendMessage {
                to_id: "t1".to_string(),
                text: "chào bí mật".to_string(),
                is_group: false,
                client_message_id: "c1".to_string(),
            },
            WireCmd::SendGif {
                to_id: "t1".to_string(),
                gif: sample_gif_item(),
                is_group: false,
                client_message_id: "c2".to_string(),
            },
            WireCmd::SearchGifs {
                keyword: "mèo".to_string(),
                offset: 48,
            },
            WireCmd::FetchGifTrending { offset: 24 },
            WireCmd::ForwardMany {
                target_id: "t2".to_string(),
                target_is_group: false,
                msgs: vec![ChatMessage {
                    id: "m1".to_string(),
                    text: "chào".to_string(),
                    ..Default::default()
                }],
                target_name: "Bình".to_string(),
            },
            WireCmd::LoadDraft {
                uin: "123".to_string(),
                thread_id: "t1".to_string(),
            },
            WireCmd::SendSeen {
                thread_id: "t1".to_string(),
                last_msg_id: "m1".to_string(),
                is_group: false,
            },
            WireCmd::SaveDraft {
                uin: "123".to_string(),
                thread_id: "t1".to_string(),
                text: "nháp".to_string(),
                reply_ref: "m9".to_string(),
            },
            WireCmd::SetMessageStarred {
                uin: "123".to_string(),
                epoch: 3,
                thread_id: "t1".to_string(),
                msg_id: "m9".to_string(),
                starred: true,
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
                call_id: "123456789".to_string(),
            },
            WireCmd::EndCall,
            WireCmd::InviteGroupCallMembers {
                user_ids: vec!["u1".to_string()],
            },
            WireCmd::SetCallMediaState {
                is_on_mic: true,
                is_on_cam: false,
            },
            WireCmd::HoldCall { hold: true },
            WireCmd::SetCallScreenShare {
                sharing: true,
                is_on_mic: false,
            },
            WireCmd::SearchMessages {
                query: "from:An".to_string(),
                generation: 3,
            },
            WireCmd::SetCallDevices {
                mic: "Micro USB".to_string(),
                camera: "Camera 0".to_string(),
                speaker: "Loa USB".to_string(),
                gain: 120,
                ns_enabled: true,
                adapt_enabled: false,
                aec_enabled: true,
                agc_enabled: true,
            },
            WireCmd::CancelDownload { id: 7 },
            WireCmd::FetchDocPreview {
                msg_id: "m1".to_string(),
                url: "https://example.invalid/doc.pdf".to_string(),
                file_name: "doc.pdf".to_string(),
            },
            WireCmd::ReadClipboardImage,
            WireCmd::CopyImageToClipboard {
                request_id: 9,
                url: "https://example.invalid/photo.jpg".to_string(),
            },
            WireCmd::CancelUploads,
            WireCmd::PrepareAttachments {
                paths: vec![std::path::PathBuf::from("/tmp/ảnh.png")],
            },
            WireCmd::SendAttachments {
                to_id: "t1".to_string(),
                is_group: false,
                items: vec![crate::chat::SendAttachmentItem {
                    id: 7,
                    path: std::path::PathBuf::from("/tmp/ảnh.png"),
                    kind: crate::chat::SendKind::Auto,
                }],
                caption: "chú thích".to_string(),
                original_hd: true,
            },
            WireCmd::FetchPoll {
                poll_id: "p1".to_string(),
            },
            WireCmd::VotePoll {
                poll_id: "p1".to_string(),
                option_ids: vec![11, 12],
            },
            WireCmd::CreatePoll {
                thread_id: "g1".to_string(),
                draft: crate::poll::PollCreateDraft {
                    question: "Ăn gì?".to_string(),
                    options: vec!["Phở".to_string(), "Cơm".to_string()],
                    allow_multi_choices: false,
                    allow_add_new_option: true,
                    is_anonymous: false,
                    is_hide_vote_preview: false,
                    expired_time: 0,
                },
            },
            WireCmd::SharePoll {
                poll_id: "p1".to_string(),
            },
            WireCmd::LockPoll {
                poll_id: "p1".to_string(),
            },
            WireCmd::AddPollOption {
                poll_id: "p1".to_string(),
                content: "Bún".to_string(),
                voted_option_ids: vec![11],
            },
            sample_prefs().to_wire_cmd(7),
            WireCmd::SetProxy {
                proxy_url: "http://proxy.invalid:8080".to_string(),
            },
            WireCmd::RequestQr,
            WireCmd::SwitchAccount {
                target_uin: "123".to_string(),
            },
            WireCmd::LoginPassword {
                phone: "0912345678".to_string(),
                pass: "mật khẩu".to_string(),
            },
            WireCmd::EditMessageCommit {
                to_id: "t1".to_string(),
                is_group: false,
                old_msg: ChatMessage {
                    id: "m1".to_string(),
                    text: "cũ".to_string(),
                    ..Default::default()
                },
                new_text: "mới".to_string(),
            },
            WireCmd::SaveMedia {
                url: "https://example.invalid/photo.jpg".to_string(),
                file_name: "photo.jpg".to_string(),
                download_dir: "/home/user/Downloads".to_string(),
                cached_path: Some(PathBuf::from("/tmp/cache/photo.jpg")),
                backup_account: "123".to_string(),
                backup_generation: 3,
            },
            WireCmd::FetchStickerImage {
                key: "stk_1_2".to_string(),
                url: "https://example.invalid/s.png".to_string(),
            },
            WireCmd::FetchBackupImage {
                account_id: "123".to_string(),
                generation: 3,
                key: "thumb_backup_3_x".to_string(),
                media_id: "m1".to_string(),
            },
            WireCmd::FetchMapPreview {
                key: "map_1".to_string(),
                lat: 10.5,
                lon: 106.5,
                zoom: 15,
                width: 300,
                height: 170,
            },
            WireCmd::LoadMediaPage {
                request_id: 42,
                thread_id: "t1".to_string(),
                has: crate::store::SearchHas::Image,
                before: Some((1_700_000_000_000, "m9".to_string())),
                limit: 24,
            },
            WireCmd::React {
                to_id: "t1".to_string(),
                is_group: false,
                msg: ChatMessage {
                    id: "m1".to_string(),
                    text: "chào".to_string(),
                    ..Default::default()
                },
                reaction: "❤".to_string(),
            },
            WireCmd::DeleteForMe {
                to_id: "t1".to_string(),
                is_group: false,
                msg: ChatMessage {
                    id: "m1".to_string(),
                    text: "chào".to_string(),
                    ..Default::default()
                },
            },
            WireCmd::RecallMessage {
                to_id: "t1".to_string(),
                is_group: false,
                msg: ChatMessage {
                    id: "m1".to_string(),
                    text: "chào".to_string(),
                    ..Default::default()
                },
            },
            WireCmd::SendSticker {
                to_id: "t1".to_string(),
                sticker_id: 21,
                cate_id: 4,
                sticker_type: 7,
                is_group: false,
            },
            WireCmd::SearchStickers {
                keyword: "mèo".to_string(),
            },
            WireCmd::PinMessage {
                thread_id: "g1".to_string(),
                is_group: true,
                msg: ChatMessage {
                    id: "m1".to_string(),
                    text: "chào".to_string(),
                    ..Default::default()
                },
                pin: true,
                topic_id: "topic9".to_string(),
            },
            WireCmd::DownloadFile {
                url: "https://example.invalid/doc.pdf".to_string(),
                file_name: "doc.pdf".to_string(),
                download_dir: "/home/user/Downloads".to_string(),
                backup_account: "123".to_string(),
                backup_generation: 3,
            },
            WireCmd::TranslateMessage {
                thread_id: "t1".to_string(),
                msg_id: "m1".to_string(),
                text: "chào bí mật".to_string(),
                target_lang: "en".to_string(),
                source_lang: "auto".to_string(),
                generation: 3,
            },
            WireCmd::LookupPhone {
                phone: "0912345678".to_string(),
            },
            WireCmd::FetchStickerStore,
            WireCmd::FetchStickerPack {
                cate_id: 4,
                name: "Động vật".to_string(),
            },
            WireCmd::FetchZInstantCard {
                msg_id: "m1".to_string(),
                url: "https://example.invalid/card.html".to_string(),
                base_card: crate::chat::OaRichCard {
                    title: Some("Cửa hàng".to_string()),
                    ..Default::default()
                },
            },
            WireCmd::MuteThread {
                thread_id: "t1".to_string(),
                is_group: false,
                duration_sec: -1,
                mute: true,
            },
            WireCmd::SetSplitPriorityInbox {
                uin: "123".to_string(),
                activation_gen: 4,
                enabled: true,
                previous: false,
                op_seq: 2,
            },
            WireCmd::UpdateArchivedThread {
                uin: "123".to_string(),
                activation_gen: 4,
                thread_id: "g1".to_string(),
                is_group: true,
                archive: true,
                previous_archived: false,
                version: 9,
                op_seq: 3,
            },
            WireCmd::SetThreadVanish {
                thread_id: "t1".to_string(),
                duration_sec: 86400,
            },
            WireCmd::DeleteThread {
                thread_id: "t1".to_string(),
                is_group: false,
                last_cli_msg_id: "c9".to_string(),
            },
            WireCmd::LeaveGroup {
                uin: "123".to_string(),
                activation_gen: 4,
                group_id: "g1".to_string(),
                silent: true,
            },
            WireCmd::FetchSocialProfile {
                target_uid: "u1".to_string(),
            },
            WireCmd::FetchMySocialAvatars { page: 1, count: 20 },
            WireCmd::FetchTimelineFeed {
                friend_uids: vec!["u1".to_string(), "u2".to_string()],
                shared_media_by_uid: HashMap::from([(
                    "u1".to_string(),
                    vec![crate::feed::FeedMedia {
                        photo_id: "p1".to_string(),
                        media_type: "image".to_string(),
                        url: "https://img.invalid/1.jpg".to_string(),
                        thumbnail: "https://img.invalid/1t.jpg".to_string(),
                        width: 640,
                        height: 480,
                    }],
                )]),
            },
            WireCmd::SendTyping {
                thread_id: "t1".to_string(),
                is_group: false,
            },
            WireCmd::SendVoice {
                to_id: "t1".to_string(),
                is_group: false,
                voice_path: "/tmp/voice.m4a".to_string(),
                voice_dir: Some("/tmp/voice".to_string()),
                mime: "audio/mp4".to_string(),
                duration_secs: 7,
            },
            WireCmd::SendQuote {
                to_id: "t1".to_string(),
                text: "trả lời".to_string(),
                quoted: ChatMessage {
                    id: "m1".to_string(),
                    text: "gốc".to_string(),
                    ..Default::default()
                },
                is_group: false,
                client_message_id: "c7".to_string(),
            },
            WireCmd::SendContactCard {
                to_id: "t1".to_string(),
                contact_uid: "u9".to_string(),
                contact_name: "Bình".to_string(),
                is_group: false,
            },
            WireCmd::FetchGroupMembers {
                group_id: "g1".to_string(),
            },
            WireCmd::CheckFriendStatus {
                user_id: "u1".to_string(),
            },
            WireCmd::AddFriend {
                user_id: "u1".to_string(),
                user_name: "An".to_string(),
            },
            WireCmd::AcceptFriend {
                user_id: "u1".to_string(),
                user_name: "An".to_string(),
            },
            WireCmd::RejectFriend {
                user_id: "u1".to_string(),
                user_name: "An".to_string(),
            },
            WireCmd::UndoFriend {
                user_id: "u1".to_string(),
                user_name: "An".to_string(),
            },
            WireCmd::RefreshBoardPins {
                thread_id: "t1".to_string(),
                is_group: true,
            },
            WireCmd::ParseLinkPreview {
                url: "https://example.invalid/a".to_string(),
            },
            WireCmd::SuggestComposerStickers {
                keyword: "mèo".to_string(),
            },
            WireCmd::FetchVideoThumbnail {
                key: "v1".to_string(),
                url: "https://example.invalid/v.mp4".to_string(),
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
        assert_eq!(events.len(), 100, "WireEvent variant count changed; extend this test");
        for wire in events {
            assert_server_roundtrip(ServerMsg::Event(Box::new(wire)));
        }
    }

    #[test]
    fn every_wire_cmd_variant_roundtrips() {
        let cmds = all_wire_cmds();
        assert_eq!(cmds.len(), 83, "WireCmd variant count changed; extend this test");
        for wire in cmds {
            assert_client_roundtrip(ClientMsg::Cmd(wire));
        }
    }

    /// The sample lists cover every wire variant exactly once: a duplicated
    /// entry would otherwise keep the length assert green while a variant
    /// silently misses its roundtrip test.
    #[test]
    fn wire_sample_lists_have_no_duplicates() {
        use crate::gui::ipc_convert::wire_cmd_to_worker;
        let mut cmd_tags: Vec<String> = all_wire_cmds()
            .iter()
            .map(|cmd| {
                serde_json::to_value(cmd).expect("cmd to value")["type"]
                    .as_str()
                    .expect("cmd tag")
                    .to_string()
            })
            .collect();
        cmd_tags.sort();
        cmd_tags.dedup();
        assert_eq!(cmd_tags.len(), 83, "all_wire_cmds has duplicates");
        for cmd in all_wire_cmds() {
            assert!(
                matches!(cmd, WireCmd::SyncDaemonPrefs { .. })
                    || wire_cmd_to_worker(cmd).is_some(),
                "every wire cmd except SyncDaemonPrefs converts back"
            );
        }
        let mut event_tags: Vec<String> = all_wire_events()
            .iter()
            .map(|ev| {
                serde_json::to_value(ev).expect("event to value")["type"]
                    .as_str()
                    .expect("event tag")
                    .to_string()
            })
            .collect();
        event_tags.sort();
        event_tags.dedup();
        assert_eq!(event_tags.len(), 100, "all_wire_events has duplicates");
    }

    /// Every variant added by the IPC-completeness wave survives
    /// wire → worker → wire (and wire event → GUI → wire), so the daemon and
    /// the viewer agree on the exact payload.
    #[test]
    fn new_wire_variants_convert_both_ways() {
        use crate::gui::ipc_convert::{wire_cmd_to_worker, worker_cmd_to_wire};
        let cmds = vec![
            WireCmd::SendTyping {
                thread_id: "t1".to_string(),
                is_group: true,
            },
            WireCmd::SendVoice {
                to_id: "t1".to_string(),
                is_group: false,
                voice_path: "/tmp/voice.m4a".to_string(),
                voice_dir: Some("/tmp/voice".to_string()),
                mime: "audio/mp4".to_string(),
                duration_secs: 7,
            },
            WireCmd::SendQuote {
                to_id: "t1".to_string(),
                text: "trả lời".to_string(),
                quoted: ChatMessage {
                    id: "m1".to_string(),
                    text: "gốc".to_string(),
                    ..Default::default()
                },
                is_group: false,
                client_message_id: "c7".to_string(),
            },
            WireCmd::SendContactCard {
                to_id: "t1".to_string(),
                contact_uid: "u9".to_string(),
                contact_name: "Bình".to_string(),
                is_group: false,
            },
            WireCmd::FetchGroupMembers {
                group_id: "g1".to_string(),
            },
            WireCmd::CheckFriendStatus {
                user_id: "u1".to_string(),
            },
            WireCmd::AddFriend {
                user_id: "u1".to_string(),
                user_name: "An".to_string(),
            },
            WireCmd::AcceptFriend {
                user_id: "u1".to_string(),
                user_name: "An".to_string(),
            },
            WireCmd::RejectFriend {
                user_id: "u1".to_string(),
                user_name: "An".to_string(),
            },
            WireCmd::UndoFriend {
                user_id: "u1".to_string(),
                user_name: "An".to_string(),
            },
            WireCmd::RefreshBoardPins {
                thread_id: "t1".to_string(),
                is_group: true,
            },
            WireCmd::ParseLinkPreview {
                url: "https://example.invalid/a".to_string(),
            },
            WireCmd::SuggestComposerStickers {
                keyword: "mèo".to_string(),
            },
            WireCmd::FetchVideoThumbnail {
                key: "v1".to_string(),
                url: "https://example.invalid/v.mp4".to_string(),
            },
        ];
        for cmd in cmds {
            let worker = wire_cmd_to_worker(cmd.clone()).expect("new wire cmd maps back");
            let back = worker_cmd_to_wire(&worker).expect("new worker cmd maps forward");
            assert_eq!(
                serde_json::to_value(&back).expect("back to value"),
                serde_json::to_value(&cmd).expect("original to value"),
            );
        }
        let events = vec![
            WireEvent::QuoteSent {
                client_message_id: "c7".to_string(),
                thread_id: "t1".to_string(),
                text: "trả lời".to_string(),
                msg_id: "m8".to_string(),
                quoted: ChatMessage {
                    id: "m1".to_string(),
                    text: "gốc".to_string(),
                    ..Default::default()
                },
            },
            WireEvent::ContactCardSent {
                client_message_id: "c8".to_string(),
                thread_id: "t1".to_string(),
                msg_id: "m9".to_string(),
                contact_uid: "u9".to_string(),
            },
            WireEvent::GroupMembersLoaded {
                group_id: "g1".to_string(),
                members: vec![crate::chat::SidebarMember {
                    id: "u1".to_string(),
                    name: "An".to_string(),
                    avatar: None,
                    role: String::new(),
                }],
            },
            WireEvent::FriendStatusChecked {
                user_id: "u1".to_string(),
                status: crate::chat::FriendshipStatus::IncomingPending,
                online: Some((true, "5 phút".to_string())),
                is_oa: false,
            },
            WireEvent::BoardPinsUpdated {
                thread_id: "t1".to_string(),
                topics: vec![crate::chat::BoardTopic {
                    id: "b1".to_string(),
                    msg_ids: vec!["m1".to_string()],
                }],
                error: Some("lỗi".to_string()),
            },
            WireEvent::LinkPreviewReady(crate::chat::LinkMetadata {
                url: "https://example.invalid/a".to_string(),
                title: "Ví dụ".to_string(),
                desc: String::new(),
                thumb: String::new(),
                src: String::new(),
            }),
            WireEvent::ComposerStickerSuggestions {
                keyword: "mèo".to_string(),
                items: vec![],
            },
            WireEvent::StickerSuggestKeywordsLoaded(vec!["mèo".to_string()]),
            WireEvent::ArchivedChatStatusSynced {
                uin: "123".to_string(),
                activation_gen: 4,
                enabled: true,
            },
            WireEvent::ArchivedChatListSynced {
                uin: "123".to_string(),
                activation_gen: 4,
                items: None,
                version: 9,
            },
            WireEvent::ScheduledListUpdated,
        ];
        for wire in events {
            let gui = wire.clone().into_gui_event();
            let back = WireEvent::from_gui_event(&gui).expect("new GUI event maps to wire");
            assert_eq!(
                serde_json::to_value(&back).expect("back to value"),
                serde_json::to_value(&wire).expect("original to value"),
            );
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
            ServerMsg::Event(Box::new(WireEvent::LoggedOut)),
            ServerMsg::ShowWindow,
            ServerMsg::OpenThread {
                thread_id: "t1".to_string(),
                reply_focus: false,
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
    fn switch_account_wire_conversions_preserve_target() {
        let worker = WorkerCmd::SwitchAccount {
            target_uin: "69213371244506407".to_string(),
        };
        let wire = worker_cmd_to_wire(&worker).expect("SwitchAccount is allowlisted");
        match &wire {
            WireCmd::SwitchAccount { target_uin } => {
                assert_eq!(target_uin, "69213371244506407");
            }
            other => panic!("unexpected wire command: {other:?}"),
        }
        match wire_cmd_to_worker(wire) {
            Some(WorkerCmd::SwitchAccount { target_uin }) => {
                assert_eq!(target_uin, "69213371244506407");
            }
            _ => panic!("SwitchAccount did not map back"),
        }
    }

    #[test]
    fn account_switch_failed_event_converts_both_ways() {
        let message = "⚠️ Lỗi chuyển tài khoản: không tìm thấy phiên".to_string();
        let wire = WireEvent::from_gui_event(&GuiEvent::AccountSwitchFailed(message.clone()))
            .expect("failure is a wire event");
        match &wire {
            WireEvent::AccountSwitchFailed(text) => assert_eq!(text, &message),
            other => panic!("unexpected wire event: {other:?}"),
        }
        match wire.into_gui_event() {
            GuiEvent::AccountSwitchFailed(text) => assert_eq!(text, message),
            _ => panic!("failure did not map back"),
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
                user_initiated: true,
                window_edge_ts: None,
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
            WireEvent::VanishExpired {
                thread_id: "t1".to_string(),
                expired_ids: vec![],
            },
            WireEvent::ReminderDue(vec![]),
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
            client_message_id: "c9".to_string(),
        };
        let rendered = format!("{cmd:?}");
        assert_eq!(rendered, "SendMessage{..}");
        assert!(!rendered.contains("bí mật"));
        let client = ClientMsg::Cmd(cmd);
        assert!(!format!("{client:?}").contains("bí mật"));
        let many = WireCmd::ForwardMany {
            target_id: "t2".to_string(),
            target_is_group: false,
            msgs: vec![ChatMessage {
                id: "m1".to_string(),
                text: "tin nhắn bí mật".to_string(),
                ..Default::default()
            }],
            target_name: "Bình".to_string(),
        };
        let rendered_many = format!("{many:?}");
        assert!(
            !rendered_many.contains("bí mật"),
            "ForwardMany Debug must redact message text: {rendered_many}"
        );
    }

    #[test]
    fn probe_zero_timeout_does_not_hang_on_absent_socket() {
        if crate::ipc::daemon_endpoint().exists() {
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
            user_initiated: true,
            window_edge_ts: Some(1_700_000_000_000),
        });
        assert_parity(|| GuiEvent::MessageTranslated {
            thread_id: "t1".to_string(),
            msg_id: "m1".to_string(),
            result: Ok("xin chào".to_string()),
            generation: 3,
        });
        assert_parity(|| GuiEvent::MessageTranslated {
            thread_id: "t1".to_string(),
            msg_id: "m1".to_string(),
            result: Err("⚠️ Lỗi dịch: hết hạn".to_string()),
            generation: 4,
        });
        assert_parity(|| GuiEvent::PhoneLookupSuccess(crate::chat::PhoneLookupResult {
            user_id: "u1".to_string(),
            display_name: "An".to_string(),
            zalo_name: "An".to_string(),
            phone: "0912345678".to_string(),
            avatar: String::new(),
            status: String::new(),
            friendship: crate::chat::FriendshipStatus::Friend,
        }));
        assert_parity(|| GuiEvent::PhoneLookupFailed("không tìm thấy".to_string()));
        assert_parity(|| GuiEvent::StickerStoreLoaded(Vec::new()));
        assert_parity(|| GuiEvent::StickerPackItemsLoaded {
            cate_id: 4,
            name: "Động vật".to_string(),
            items: Vec::new(),
        });
        assert_parity(|| GuiEvent::ZInstantCardLoaded {
            msg_id: "m1".to_string(),
            card: crate::chat::OaRichCard {
                title: Some("Cửa hàng".to_string()),
                ..Default::default()
            },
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
            show_share_screen_btn: true,
        });
        assert_parity(|| GuiEvent::MessageSent {
            client_message_id: "c1".to_string(),
            thread_id: "t1".to_string(),
            text: "hi".to_string(),
            msg_id: "m1".to_string(),
        });
        assert_parity(|| GuiEvent::GifSent {
            client_message_id: "c9".to_string(),
            thread_id: "t1".to_string(),
            msg_id: "m9".to_string(),
            gif_id: "abc123".to_string(),
            gif: sample_gif_item(),
        });
        assert_parity(|| GuiEvent::GifSearchResults {
            keyword: "mèo".to_string(),
            offset: 24,
            items: vec![sample_gif_item()],
        });
        assert_parity(|| GuiEvent::GifTrendingLoaded {
            offset: 0,
            items: vec![sample_gif_item()],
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
    /// Legacy `SetCallDevices` frames without the toggle fields decode as off
    /// for NS/adaptation and on for the APM stages.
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
                aec_enabled: true,
                agc_enabled: true,
                ..
            }
        ));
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

    fn sample_prefs() -> DaemonPrefs {
        DaemonPrefs {
            enable_notifications: false,
            sound: true,
            tray_bubble_mode: TrayBubbleMode::Simple,
            muted_threads: HashMap::from([("t1".to_string(), 1_700_000_000)]),
            hidden_threads: BTreeSet::from(["t2".to_string()]),
            preview_hidden_threads: BTreeSet::from(["t3".to_string()]),
            privacy_blockers: PrivacyBlockers {
                typing: true,
                delivered: false,
                seen: true,
            },
            app_locked: true,
            hide_when_locked: true,
            dnd_until: 1_800_000_000,
        }
    }

    #[test]
    fn sync_daemon_prefs_wire_shape_is_frozen() {
        let prefs = sample_prefs();
        let env: Envelope<ClientMsg> = Envelope {
            v: PROTOCOL_V,
            seq: 3,
            body: ClientMsg::Cmd(prefs.to_wire_cmd(7)),
        };
        let value = serde_json::to_value(&env).expect("sync prefs serializes");
        assert_eq!(
            value,
            serde_json::json!({
                "v": PROTOCOL_V,
                "seq": 3,
                "body": {
                    "t": "cmd",
                    "type": "sync_daemon_prefs",
                    "epoch": 7,
                    "enable_notifications": false,
                    "sound": true,
                    "tray_bubble_mode": "simple",
                    "muted_threads": {"t1": 1_700_000_000i64},
                    "hidden_threads": ["t2"],
                    "preview_hidden_threads": ["t3"],
                    "privacy_blockers": {"typing": true, "delivered": false, "seen": true},
                    "app_locked": true,
                    "hide_when_locked": true,
                    "dnd_until": 1_800_000_000u64
                }
            }),
            "the SyncDaemonPrefs wire shape is frozen once merged"
        );
        let decoded: Envelope<ClientMsg> =
            serde_json::from_value(value).expect("sync prefs decodes");
        match decoded.body {
            ClientMsg::Cmd(cmd) => {
                assert_eq!(cmd.sync_daemon_prefs(), Some((7, prefs.clone())));
                assert!(
                    wire_cmd_to_worker(cmd).is_none(),
                    "SyncDaemonPrefs has no worker command: the bridge consumes it"
                );
            }
            other => panic!("expected Cmd(SyncDaemonPrefs), got {other:?}"),
        }
    }

    #[test]
    fn dnd_until_encoding_is_unix_seconds_with_zero_off() {
        let mut prefs = sample_prefs();
        prefs.enable_notifications = true;
        prefs.dnd_until = 0;
        assert!(!prefs.dnd_active(), "0 means do-not-disturb is off");
        assert!(prefs.notifications_active());
        prefs.dnd_until = (crate::login::unix_now() as u64) + 3600;
        assert!(prefs.dnd_active(), "now < dnd_until is active");
        assert!(!prefs.notifications_active());
        prefs.dnd_until = 1;
        assert!(!prefs.dnd_active(), "a past deadline is inactive");
    }

    #[test]
    fn set_proxy_forwards_both_ways_and_never_prints_the_url() {
        let worker = WorkerCmd::SetProxy {
            proxy_url: "http://proxy.invalid:8080".to_string(),
        };
        let wire = worker_cmd_to_wire(&worker).expect("SetProxy is allowlisted");
        assert!(matches!(wire, WireCmd::SetProxy { .. }));
        assert_eq!(format!("{wire:?}"), "SetProxy{..}");
        let back = wire_cmd_to_worker(wire).expect("SetProxy converts back");
        assert!(matches!(
            back,
            WorkerCmd::SetProxy { ref proxy_url } if proxy_url == "http://proxy.invalid:8080"
        ));
    }

    #[test]
    fn set_call_screen_share_roundtrips_both_ways() {
        assert_eq!(PROTOCOL_V, 1);
        let worker = WorkerCmd::SetCallScreenShare {
            sharing: true,
            is_on_mic: true,
        };
        let wire = worker_cmd_to_wire(&worker).expect("SetCallScreenShare is allowlisted");
        assert!(matches!(
            wire,
            WireCmd::SetCallScreenShare {
                sharing: true,
                is_on_mic: true
            }
        ));
        let wire_json = serde_json::to_string(&wire).expect("wire cmd serializes");
        let decoded: WireCmd = serde_json::from_str(&wire_json).expect("wire cmd round-trips");
        assert!(matches!(
            decoded,
            WireCmd::SetCallScreenShare {
                sharing: true,
                is_on_mic: true
            }
        ));
        let back = wire_cmd_to_worker(decoded).expect("SetCallScreenShare converts back");
        assert!(matches!(
            back,
            WorkerCmd::SetCallScreenShare {
                sharing: true,
                is_on_mic: true
            }
        ));
    }

    #[test]
    fn call_screen_share_event_roundtrips_both_ways() {
        let gui = GuiEvent::CallScreenShareChanged {
            sharing: true,
            self_sharing: false,
            sharer_uid: "u9".to_string(),
            sharer_name: "An".to_string(),
            show_share_screen_btn: true,
            cam_enabled: false,
        };
        let wire = WireEvent::from_gui_event(&gui).expect("share event maps to wire");
        let wire_json = serde_json::to_string(&wire).expect("wire event serializes");
        let decoded: WireEvent = serde_json::from_str(&wire_json).expect("wire event round-trips");
        assert!(matches!(
            decoded,
            WireEvent::CallScreenShareChanged {
                sharing: true,
                self_sharing: false,
                ..
            }
        ));
        let back = decoded.into_gui_event();
        assert!(matches!(
            back,
            GuiEvent::CallScreenShareChanged {
                sharing: true,
                self_sharing: false,
                ref sharer_uid,
                ref sharer_name,
                show_share_screen_btn: true,
                cam_enabled: false,
            } if sharer_uid == "u9" && sharer_name == "An"
        ));
    }

    #[test]
    fn incoming_call_without_share_flag_decodes_as_shown() {
        let decoded: WireEvent = serde_json::from_str(
            r#"{"type":"incoming_call","c":{"call_id":5,"caller_id":"u1","caller_name":"An","is_video":true,"is_group":false}}"#,
        )
        .expect("legacy incoming call frame decodes");
        assert!(matches!(
            decoded,
            WireEvent::IncomingCall {
                show_share_screen_btn: true,
                ..
            }
        ));
    }

    #[test]
    fn proxy_updated_roundtrips_and_redacts_debug() {
        let secret = "s3cret";
        let raw = format!("http://user:{secret}@proxy.invalid:8080");
        let gui = GuiEvent::ProxyUpdated(Ok(Some(raw.clone())));
        let wire = WireEvent::from_gui_event(&gui).expect("ProxyUpdated maps to wire");
        let rendered = format!("{wire:?}");
        assert!(!rendered.contains(secret), "Debug leaked the proxy secret: {rendered}");
        assert!(matches!(
            wire.into_gui_event(),
            GuiEvent::ProxyUpdated(Ok(Some(ref url))) if url == &raw
        ));

        let wire = WireEvent::from_gui_event(&GuiEvent::ProxyUpdated(Ok(None)))
            .expect("cleared proxy maps to wire");
        assert!(matches!(wire.into_gui_event(), GuiEvent::ProxyUpdated(Ok(None))));

        let wire = WireEvent::from_gui_event(&GuiEvent::ProxyUpdated(Err(
            "lỗi cấu hình".to_string(),
        )))
        .expect("proxy error maps to wire");
        assert!(matches!(
            wire.into_gui_event(),
            GuiEvent::ProxyUpdated(Err(ref error)) if error == "lỗi cấu hình"
        ));
    }

    #[test]
    fn hold_call_roundtrips_worker_wire_and_serde() {
        for hold in [true, false] {
            let wire_cmd = worker_cmd_to_wire(&WorkerCmd::HoldCall { hold })
                .expect("HoldCall maps to wire");
            assert!(matches!(wire_cmd, WireCmd::HoldCall { hold: h } if h == hold));
            match wire_cmd_to_worker(wire_cmd) {
                Some(WorkerCmd::HoldCall { hold: back }) => assert_eq!(back, hold),
                _ => panic!("expected HoldCall worker"),
            }
        }

        let encoded =
            serde_json::to_string(&WireCmd::HoldCall { hold: true }).expect("HoldCall encodes");
        assert!(encoded.contains("\"hold_call\""), "tag missing: {encoded}");
        assert!(encoded.contains("\"hold\":true"), "payload missing: {encoded}");
        let decoded: WireCmd =
            serde_json::from_str(&encoded).expect("HoldCall frame decodes");
        assert!(matches!(decoded, WireCmd::HoldCall { hold: true }));
        assert!(format!("{decoded:?}").contains("HoldCall"));
    }
}
