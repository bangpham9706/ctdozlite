// TEMP STUB — integrator replaces
//! Temporary stub of the frozen ADR 0005 IPC protocol (`src/ipc.rs`).
//!
//! The real module is built by the transport builder in parallel; this stub
//! only provides signature-correct bodies so the GUI client compiles against
//! the frozen contract. The integrator discards this file wholesale.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::chat::{ChatMessage, Thread};
use crate::gui::LocalHistoryRequest;
use crate::gui::{GuiEvent, WorkerCmd};

pub const PROTOCOL_V: u32 = 1;
pub const MAX_FRAME_BYTES: u32 = 32 * 1024 * 1024;

#[derive(Clone, Serialize, Deserialize)]
pub struct Envelope<T> {
    pub v: u32,
    pub seq: u64,
    pub body: T,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ClientMsg {
    Hello {
        protocol: u32,
        client_version: String,
        wants_snapshot: bool,
        open_thread: Option<String>,
    },
    Cmd(WireCmd),
    Ping {
        nonce: u64,
    },
    Bye,
}

#[derive(Clone, Serialize, Deserialize)]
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

#[derive(Clone, Serialize, Deserialize)]
pub struct AccountInfo {
    pub uin: String,
    pub name: String,
    pub avatar: Option<String>,
    pub send2me_id: String,
    pub is_logged_in: bool,
    pub expired: bool,
    pub epoch: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum WireCmd {
    RefreshThreads,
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

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotKind {
    Normal,
    Live,
    Sync,
    Startup,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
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
    TypingEventsReceived(Vec<crate::chat::TypingEvent>),
    SeenEventsReceived(Vec<crate::chat::SeenEvent>),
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
    pub fn from_gui_event(ev: &GuiEvent) -> Option<Self> {
        match ev {
            GuiEvent::ThreadsUpdated {
                account,
                epoch,
                threads,
            } => Some(WireEvent::Threads {
                kind: SnapshotKind::Normal,
                account: account.clone(),
                epoch: *epoch,
                threads: threads.clone(),
            }),
            GuiEvent::LiveThreadsUpdated {
                account,
                epoch,
                threads,
            } => Some(WireEvent::Threads {
                kind: SnapshotKind::Live,
                account: account.clone(),
                epoch: *epoch,
                threads: threads.clone(),
            }),
            GuiEvent::SyncThreadsUpdated {
                account,
                epoch,
                threads,
            } => Some(WireEvent::Threads {
                kind: SnapshotKind::Sync,
                account: account.clone(),
                epoch: *epoch,
                threads: threads.clone(),
            }),
            GuiEvent::StartupThreadsLoaded {
                account,
                epoch,
                threads,
            } => Some(WireEvent::Threads {
                kind: SnapshotKind::Startup,
                account: account.clone(),
                epoch: *epoch,
                threads: threads.clone(),
            }),
            GuiEvent::FriendsLoaded {
                account,
                epoch,
                ids,
            } => Some(WireEvent::FriendsLoaded {
                account: account.clone(),
                epoch: *epoch,
                ids: ids.iter().cloned().collect(),
            }),
            GuiEvent::MuteSnapshotSynced {
                account,
                epoch,
                mute_map,
            } => Some(WireEvent::MuteSnapshotSynced {
                account: account.clone(),
                epoch: *epoch,
                mute_map: mute_map.clone(),
            }),
            GuiEvent::HistoryThreadsLoaded {
                threads,
                account_uin,
                epoch,
            } => Some(WireEvent::HistoryThreadsLoaded {
                threads: threads.clone(),
                account_uin: account_uin.clone(),
                epoch: *epoch,
            }),
            GuiEvent::LocalHistoryLoaded { request, thread } => {
                Some(WireEvent::LocalHistoryLoaded {
                    request: request.clone(),
                    thread: thread.clone(),
                })
            }
            GuiEvent::LoginSuccess { name, uin, avatar } => Some(WireEvent::LoginSuccess {
                name: name.clone(),
                uin: uin.clone(),
                avatar: avatar.clone(),
            }),
            GuiEvent::LoginFailed(msg) => Some(WireEvent::LoginFailed(msg.clone())),
            GuiEvent::SessionExpired(msg) => Some(WireEvent::SessionExpired(msg.clone())),
            GuiEvent::SessionUnreachable(msg) => Some(WireEvent::SessionUnreachable(msg.clone())),
            GuiEvent::LoggedOut => Some(WireEvent::LoggedOut),
            GuiEvent::MessageSent {
                client_message_id,
                thread_id,
                text,
                msg_id,
            } => Some(WireEvent::MessageSent {
                client_message_id: client_message_id.clone(),
                thread_id: thread_id.clone(),
                text: text.clone(),
                msg_id: msg_id.clone(),
            }),
            GuiEvent::AttachmentSent { thread_id, msg } => Some(WireEvent::AttachmentSent {
                thread_id: thread_id.clone(),
                msg: msg.clone(),
            }),
            GuiEvent::SendFailed {
                thread_id,
                text,
                error,
            } => Some(WireEvent::SendFailed {
                thread_id: thread_id.clone(),
                text: text.clone(),
                error: error.clone(),
            }),
            GuiEvent::MessageEdited {
                thread_id,
                old_msg_id,
                old_text,
                new_text,
                new_msg_id,
                new_ts,
            } => Some(WireEvent::MessageEdited {
                thread_id: thread_id.clone(),
                old_msg_id: old_msg_id.clone(),
                old_text: old_text.clone(),
                new_text: new_text.clone(),
                new_msg_id: new_msg_id.clone(),
                new_ts: *new_ts,
            }),
            GuiEvent::MessageDeleted {
                thread_id,
                msg_id,
                ts,
            } => Some(WireEvent::MessageDeleted {
                thread_id: thread_id.clone(),
                msg_id: msg_id.clone(),
                ts: *ts,
            }),
            GuiEvent::MessageRecalled {
                thread_id,
                msg_id,
                ts,
            } => Some(WireEvent::MessageRecalled {
                thread_id: thread_id.clone(),
                msg_id: msg_id.clone(),
                ts: *ts,
            }),
            GuiEvent::TypingEventsReceived(events) => {
                Some(WireEvent::TypingEventsReceived(events.clone()))
            }
            GuiEvent::SeenEventsReceived(events) => {
                Some(WireEvent::SeenEventsReceived(events.clone()))
            }
            GuiEvent::StatusUpdate(msg) => Some(WireEvent::StatusUpdate(msg.clone())),
            GuiEvent::RefreshFinished {
                threads,
                messages,
                errors,
                manual,
            } => Some(WireEvent::RefreshFinished {
                threads: *threads,
                messages: *messages,
                errors: errors.clone(),
                manual: *manual,
            }),
            GuiEvent::HistoryReachedStart {
                thread_id,
                account_uin,
            } => Some(WireEvent::HistoryReachedStart {
                thread_id: thread_id.clone(),
                account_uin: account_uin.clone(),
            }),
            GuiEvent::HistoryLoadFinished {
                thread_id,
                account_uin,
                completed,
            } => Some(WireEvent::HistoryLoadFinished {
                thread_id: thread_id.clone(),
                account_uin: account_uin.clone(),
                completed: *completed,
            }),
            GuiEvent::HistoryStatusUpdate { text, account_uin } => {
                Some(WireEvent::HistoryStatusUpdate {
                    text: text.clone(),
                    account_uin: account_uin.clone(),
                })
            }
            GuiEvent::IncomingCall {
                call_id,
                caller_id,
                caller_name,
                is_video,
                is_group,
            } => Some(WireEvent::IncomingCall {
                call_id: *call_id,
                caller_id: caller_id.clone(),
                caller_name: caller_name.clone(),
                is_video: *is_video,
                is_group: *is_group,
            }),
            GuiEvent::CallStateChanged(msg) => Some(WireEvent::CallStateChanged(msg.clone())),
            GuiEvent::CallRejected { code, reason } => Some(WireEvent::CallRejected {
                code: *code,
                reason: reason.clone(),
            }),
            _ => None,
        }
    }

    pub fn into_gui_event(self) -> GuiEvent {
        match self {
            WireEvent::Threads {
                kind,
                account,
                epoch,
                threads,
            } => match kind {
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
                },
            },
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
            WireEvent::LoginFailed(msg) => GuiEvent::LoginFailed(msg),
            WireEvent::SessionExpired(msg) => GuiEvent::SessionExpired(msg),
            WireEvent::SessionUnreachable(msg) => GuiEvent::SessionUnreachable(msg),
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
            WireEvent::StatusUpdate(msg) => GuiEvent::StatusUpdate(msg),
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
            WireEvent::CallStateChanged(msg) => GuiEvent::CallStateChanged(msg),
            WireEvent::CallRejected { code, reason } => GuiEvent::CallRejected { code, reason },
        }
    }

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

pub fn worker_cmd_to_wire(cmd: &WorkerCmd) -> Option<WireCmd> {
    match cmd {
        WorkerCmd::RefreshThreads | WorkerCmd::RefreshThreadsManual => {
            Some(WireCmd::RefreshThreads)
        }
        WorkerCmd::LoadLocalHistory(request) => Some(WireCmd::LoadLocalHistory {
            request: request.clone(),
        }),
        WorkerCmd::LoadGroupHistory {
            group_id,
            is_group,
            have,
            user_initiated,
        } => Some(WireCmd::LoadGroupHistory {
            group_id: group_id.clone(),
            is_group: *is_group,
            have: *have,
            user_initiated: *user_initiated,
        }),
        WorkerCmd::SendMessage {
            to_id,
            text,
            is_group,
        } => Some(WireCmd::SendMessage {
            to_id: to_id.clone(),
            text: text.clone(),
            is_group: *is_group,
        }),
        WorkerCmd::SendSeen {
            thread_id,
            last_msg_id,
            is_group,
        } => Some(WireCmd::SendSeen {
            thread_id: thread_id.clone(),
            last_msg_id: last_msg_id.clone(),
            is_group: *is_group,
        }),
        WorkerCmd::Logout => Some(WireCmd::Logout),
        WorkerCmd::StartCall {
            partner_id,
            partner_name,
            partner_avatar,
            is_video,
            is_group,
        } => Some(WireCmd::StartCall {
            partner_id: partner_id.clone(),
            partner_name: partner_name.clone(),
            partner_avatar: partner_avatar.clone(),
            is_video: *is_video,
            is_group: *is_group,
        }),
        WorkerCmd::AnswerCall {
            accept,
            cam_start_off,
        } => Some(WireCmd::AnswerCall {
            accept: *accept,
            cam_start_off: *cam_start_off,
        }),
        WorkerCmd::EndCall => Some(WireCmd::EndCall),
        WorkerCmd::InviteGroupCallMembers { user_ids } => Some(WireCmd::InviteGroupCallMembers {
            user_ids: user_ids.clone(),
        }),
        WorkerCmd::SetCallMediaState {
            is_on_mic,
            is_on_cam,
        } => Some(WireCmd::SetCallMediaState {
            is_on_mic: *is_on_mic,
            is_on_cam: *is_on_cam,
        }),
        _ => None,
    }
}

pub fn wire_cmd_to_worker(cmd: WireCmd) -> WorkerCmd {
    match cmd {
        WireCmd::RefreshThreads => WorkerCmd::RefreshThreads,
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
            last_msg_id,
            is_group,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeResult {
    Available,
    Busy,
    Incompatible,
    Absent,
}

/// Unix IPC stream type; on non-Unix platforms `connect` always fails so
/// callers fall back to the standalone path (ADR 0005, M1 is Unix-only).
#[cfg(unix)]
pub type IpcStream = std::os::unix::net::UnixStream;
#[cfg(not(unix))]
pub type IpcStream = std::net::TcpStream;

pub fn daemon_endpoint() -> std::path::PathBuf {
    std::path::PathBuf::from("ctdozlite-ipc.sock")
}

#[cfg(unix)]
pub fn connect() -> std::io::Result<IpcStream> {
    std::os::unix::net::UnixStream::connect(daemon_endpoint())
}

#[cfg(not(unix))]
pub fn connect() -> std::io::Result<IpcStream> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "IPC is Unix-only in M1",
    ))
}

#[cfg(unix)]
pub fn bind_listener() -> std::io::Result<std::os::unix::net::UnixListener> {
    std::os::unix::net::UnixListener::bind(daemon_endpoint())
}

#[cfg(not(unix))]
pub fn bind_listener() -> std::io::Result<std::net::TcpListener> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "IPC is Unix-only in M1",
    ))
}

/// Write one length-prefixed JSON frame.
pub fn write_frame<T: Serialize>(
    writer: &mut impl Write,
    frame: &Envelope<T>,
) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(frame)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    if bytes.len() > MAX_FRAME_BYTES as usize {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    writer.write_all(&(bytes.len() as u32).to_le_bytes())?;
    writer.write_all(&bytes)?;
    writer.flush()
}

/// Read one length-prefixed JSON frame. `Ok(None)` is a clean EOF before a
/// new frame; a mid-frame EOF is an error.
pub fn read_frame<T: DeserializeOwned>(
    reader: &mut impl Read,
) -> std::io::Result<Option<Envelope<T>>> {
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes(len_buf);
    if len > MAX_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    let mut buf = vec![0u8; len as usize];
    reader.read_exact(&mut buf)?;
    let frame: Envelope<T> = serde_json::from_slice(&buf)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    Ok(Some(frame))
}

pub fn probe_daemon(timeout: Duration) -> ProbeResult {
    let mut stream = match connect() {
        Ok(s) => s,
        Err(_) => return ProbeResult::Absent,
    };
    #[cfg(unix)]
    {
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
    }
    let hello = Envelope {
        v: PROTOCOL_V,
        seq: 0,
        body: ClientMsg::Hello {
            protocol: PROTOCOL_V,
            client_version: env!("CARGO_PKG_VERSION").to_string(),
            wants_snapshot: false,
            open_thread: None,
        },
    };
    if write_frame(&mut stream, &hello).is_err() {
        return ProbeResult::Absent;
    }
    match read_frame::<ServerMsg>(&mut stream) {
        Ok(Some(frame)) => match frame.body {
            ServerMsg::HelloAck {
                client_attached, ..
            } => {
                if client_attached {
                    ProbeResult::Busy
                } else {
                    ProbeResult::Available
                }
            }
            ServerMsg::Error { code, .. } if code == "Busy" => ProbeResult::Busy,
            ServerMsg::Error { .. } => ProbeResult::Incompatible,
            _ => ProbeResult::Absent,
        },
        _ => ProbeResult::Absent,
    }
}
