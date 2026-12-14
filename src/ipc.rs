// TEMP STUB — integrator replaces
//! Temporary stub of the ADR 0005 frozen IPC types (docs/adr/0005-two-process-ipc.md).
//!
//! The real `src/ipc.rs` is built by the transport builder in parallel; this
//! stub only exists so `src/main.rs` (daemon-owner slice) compiles pre-merge.
//! Shapes follow the ADR; `Serialize`/`Deserialize` derives are omitted here
//! because `LocalHistoryRequest`, `TypingEvent` and `SeenEvent` gain them only
//! in the real file. Conversion functions are signature-correct no-ops.
//!
//! NOTE for the integrator: `probe_daemon` here takes an extra
//! `open_thread: Option<String>` parameter beyond the ADR's
//! `probe_daemon(timeout)` signature, so `main.rs` can forward the
//! `--open-thread` argv through the probe hello. Reconcile with the real
//! transport signature on merge.

use std::collections::HashMap;
use std::time::Duration;

use crate::chat::{ChatMessage, SeenEvent, Thread, TypingEvent};
use crate::gui::{GuiEvent, LocalHistoryRequest, WorkerCmd};

pub const PROTOCOL_V: u32 = 1;
pub const MAX_FRAME_BYTES: u32 = 32 * 1024 * 1024;

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Envelope<T> {
    pub v: u32,
    pub seq: u64,
    pub body: T,
}

// TEMP STUB: derives omitted (see module docs); real file adds them.
pub enum ClientMsg {
    Hello {
        protocol: u32,
        client_version: String,
        wants_snapshot: bool,
        open_thread: Option<String>,
    },
    Cmd(WireCmd),
    Ping { nonce: u64 },
    Bye,
}

// TEMP STUB: derives omitted (see module docs); real file adds them.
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
    SnapshotThread { thread: Thread },
    SnapshotEnd { seq: u64 },
    Event(WireEvent),
    ShowWindow,
    OpenThread { thread_id: String },
    Pong { nonce: u64 },
    Error { code: String, message: String },
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct AccountInfo {
    pub uin: String,
    pub name: String,
    pub avatar: Option<String>,
    pub send2me_id: String,
    pub is_logged_in: bool,
    pub expired: bool,
    pub epoch: u64,
}

// TEMP STUB: call variants carry no fields here; the ADR writes `{ .. }` and
// the real payloads are owned by the transport builder.
pub enum WireCmd {
    RefreshThreads,
    LoadLocalHistory { request: LocalHistoryRequest },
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
    StartCall,
    AnswerCall,
    EndCall,
    InviteGroupCallMembers,
    SetCallMediaState,
}

// TEMP STUB: derives omitted (see module docs); real file adds them.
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
    AttachmentSent { thread_id: String, msg: ChatMessage },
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
    MessageDeleted { thread_id: String, msg_id: String, ts: i64 },
    MessageRecalled { thread_id: String, msg_id: String, ts: i64 },
    TypingEventsReceived(Vec<TypingEvent>),
    SeenEventsReceived(Vec<SeenEvent>),
    StatusUpdate(String),
    RefreshFinished {
        threads: usize,
        messages: usize,
        errors: Vec<String>,
        manual: bool,
    },
    HistoryReachedStart { thread_id: String, account_uin: String },
    HistoryLoadFinished {
        thread_id: String,
        account_uin: String,
        completed: bool,
    },
    HistoryStatusUpdate { text: String, account_uin: String },
    IncomingCall {
        call_id: i64,
        caller_id: String,
        caller_name: String,
        is_video: bool,
        is_group: bool,
    },
    CallStateChanged(String),
    CallRejected { code: i64, reason: String },
}

pub enum SnapshotKind {
    Normal,
    Live,
    Sync,
    Startup,
}

impl WireEvent {
    /// TEMP STUB: always `None` (event stays in-process).
    pub fn from_gui_event(_ev: &GuiEvent) -> Option<Self> {
        None
    }

    /// TEMP STUB: no conversion implemented.
    pub fn into_gui_event(self) -> GuiEvent {
        panic!("TEMP STUB ipc: WireEvent::into_gui_event not implemented")
    }

    /// TEMP STUB: no epoch ever carried.
    pub fn account_epoch(&self) -> Option<(String, u64)> {
        None
    }
}

/// TEMP STUB: always `None` (command is dropped in remote mode).
pub fn worker_cmd_to_wire(_cmd: &WorkerCmd) -> Option<WireCmd> {
    None
}

/// TEMP STUB: no conversion implemented.
pub fn wire_cmd_to_worker(_cmd: WireCmd) -> WorkerCmd {
    panic!("TEMP STUB ipc: wire_cmd_to_worker not implemented")
}

/// Outcome of probing for a running daemon (ADR 0005 D2). The probe uses
/// `wants_snapshot: false`, so it never attaches as a client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeResult {
    /// Daemon ACK, no GUI client attached: the caller may attach remotely.
    Available,
    /// Daemon ACK, a GUI client is already attached: the probe hello already
    /// forwarded Show/OpenThread to it.
    Busy,
    /// A daemon answered with an incompatible protocol: never fall back.
    Incompatible,
    /// No daemon answered (absent socket or timeout): standalone path.
    Absent,
}

/// TEMP STUB: always `Absent`. See the module docs for the signature note
/// (extra `open_thread` parameter vs. the ADR's `probe_daemon(timeout)`).
pub fn probe_daemon(_timeout: Duration, _open_thread: Option<String>) -> ProbeResult {
    ProbeResult::Absent
}
