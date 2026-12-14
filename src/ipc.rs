//! Two-process IPC between the resident daemon and the GUI viewer (ADR 0005, M1).
//!
//! Framing is a `u32` little-endian length prefix followed by `serde_json`
//! bytes; one frame carries one [`Envelope`]. Transport is a Unix socket in
//! the data directory in M1. On non-Unix platforms [`connect`] always errors
//! so callers fall back to the standalone in-process path.

use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::time::Duration;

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
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
// ADR 0005 freezes `Event(WireEvent)` unboxed; the large variants carry
// heap payloads on a socket, so boxing them would only churn call sites.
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
#[derive(Clone, Debug, Serialize, Deserialize)]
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
            },
            GuiEvent::StartupThreadsLoaded {
                account,
                epoch,
                threads,
                ..
            } => WireEvent::Threads {
                kind: SnapshotKind::Startup,
                account: account.clone(),
                epoch: *epoch,
                threads: threads.clone(),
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
            _ => return None,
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
            } => {
                // `fresh`/`settings_fresh` are serde-skipped, so they never
                // cross the wire. Normal/Live/Sync payloads carry the
                // daemon's authoritative read cursors and mute settings;
                // stamp them fresh so the GUI merge applies them. Startup
                // snapshot threads keep their defaults.
                if matches!(
                    kind,
                    SnapshotKind::Normal | SnapshotKind::Live | SnapshotKind::Sync
                ) {
                    for thread in &mut threads {
                        thread.unread.fresh = true;
                        thread.unread.settings_fresh = true;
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
                    // The wire `Threads` variant carries no identity fields, so
                    // a relayed Startup event reconstructs with empty identity;
                    // the snapshot path in the IPC client injects the full
                    // `AccountInfo` identity instead (fix wave).
                    SnapshotKind::Startup => GuiEvent::StartupThreadsLoaded {
                        account,
                        epoch,
                        threads,
                        name: String::new(),
                        avatar: None,
                        send2me_id: String::new(),
                        is_logged_in: false,
                        expired: false,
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
            _ => None,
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
        _ => return None,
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
/// is fatal (`InvalidInput`, close the connection), while a decode failure
/// (malformed JSON, unknown message tags) is recoverable (`InvalidData`):
/// the frame bytes have still been consumed exactly, so the next frame
/// reads correctly and the caller may reply and continue.
pub fn read_envelope<T: DeserializeOwned>(reader: &mut impl Read) -> io::Result<Envelope<T>> {
    let payload = read_frame(reader)?;
    serde_json::from_slice(&payload)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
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
        // A socket that cannot be locked down to 0600 stays unbound (the
        // returned error drops the listener): D4's trust boundary is the mode.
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
/// [`PROTOCOL_V`]) to [`ProbeResult::Incompatible`]. Connection failures
/// and timeouts map to [`ProbeResult::Absent`].
pub fn probe_daemon(timeout: Duration, open_thread: Option<String>, want_show: bool) -> ProbeResult {
    let mut stream = match connect() {
        Ok(stream) => stream,
        Err(_) => return ProbeResult::Absent,
    };
    #[cfg(unix)]
    {
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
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
    let reply: Envelope<ServerMsg> = match read_envelope(&mut stream) {
        Ok(reply) => reply,
        // Something answered but spoke gibberish (undecodable, or a fatal
        // oversize frame): never fall back (ADR 0005 D2).
        Err(e)
            if e.kind() == io::ErrorKind::InvalidData
                || e.kind() == io::ErrorKind::InvalidInput =>
        {
            return ProbeResult::Incompatible
        }
        Err(_) => return ProbeResult::Absent,
    };
    let result = if reply.v != PROTOCOL_V {
        // Envelope version mismatch: the peer is not speaking this protocol.
        ProbeResult::Incompatible
    } else {
        match &reply.body {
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
        }
    };
    let bye = Envelope {
        v: PROTOCOL_V,
        seq: 1,
        body: ClientMsg::Bye,
    };
    let _ = write_envelope(&mut stream, &bye);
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
        // Fatal on the read path: framing is lost, callers must close.
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        // Writing an oversize payload is rejected before anything is sent.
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

        // The bogus frame was consumed exactly; the next frame decodes cleanly.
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
    fn nested_envelope_and_event_roundtrip() {
        // Exercises the nested internally-tagged ClientMsg/ServerMsg plus
        // WireEvent/WireCmd layers over serde_json.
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
            }) => {
                assert_eq!(*kind, SnapshotKind::Startup);
                assert_eq!(account, "123");
                assert_eq!(*epoch, 9);
                assert_eq!(threads.len(), 1);
                assert_eq!(threads[0].id, "t1");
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

        // Nested struct variants must roundtrip too.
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
        // Tuple variants nested inside the internally-tagged `ServerMsg`:
        // `StatusUpdate` is the common toast path and the typing/seen
        // variants carry a `Vec`. The struct/unit cases above do not
        // cover this shape, so roundtrip each one explicitly.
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

        // into_gui_event stamps fresh/settings_fresh for Normal/Live/Sync
        // threads only, never for Startup snapshot threads.
        for (kind, stamped) in [
            (SnapshotKind::Normal, true),
            (SnapshotKind::Live, true),
            (SnapshotKind::Sync, true),
            (SnapshotKind::Startup, false),
        ] {
            let wire = WireEvent::Threads {
                kind,
                account: "123".to_string(),
                epoch: 4,
                threads: vec![Thread::default()],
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
}
