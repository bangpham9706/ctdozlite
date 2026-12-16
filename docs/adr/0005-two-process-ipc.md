# ADR 0005 — Two-process IPC: resident daemon owner, GUI as viewer

Status: accepted for milestone 1 (M1). Branch `feat/background-notifications`
base + this ADR. Three read-only design reports (transport, lifecycle,
GUI-as-client) were reconciled into the decisions below; where they
conflicted, this file wins.

## Goal (M1 only)

The daemon (`--daemon`, and `--hidden` on Wayland) becomes the permanent
owner: instance lock, `Session`, SQLite store, all polling/sockets,
tray, OS notifications, calls. The GUI attaches over IPC as a lock-free
viewer: it displays threads/messages from the daemon snapshot/live
events and can send a text message (plus seen, history load, refresh,
call signalling). Closing the GUI detaches; the daemon keeps running.
No daemon → today's in-process GUI, unchanged (fallback).

Explicitly deferred (M2+): QR/password login over IPC and spawning a
signed-out daemon, account switch/add-account over IPC, settings sync
(daemon loads settings once at start; GUI edits while attached take
effect for the daemon only after daemon restart), backup/print/
doc-preview/sticker-image/video pipelines, self-updater orchestration
(updateapply in Remote mode drops with a toast), Windows named pipes
and macOS (probe always absent → standalone, as today), multi-client,
auto-spawning a daemon on plain GUI launch, pending-send queue while
disconnected, idle-timeout daemon exit, SIGTERM→drain, tray-quit drain
handshake (daemon exit while attached = GUI sees disconnect).

## Decisions

- D1. Daemon never exits to show the GUI. Show (tray/banner/second
  launch) = forward `ShowWindow`/`OpenThread` to the attached client,
  or spawn a GUI client process (existing `launch_gui` minus the
  `--takeover` arg, minus the following `process::exit(0)`), and keep
  running. The drop-guard/spawn/exit/reacquire block in
  `src/gui/daemon.rs` is deleted.
- D2. GUI launch probes IPC *before* lock acquisition and session load.
  Compatible ACK and no client attached → Remote client (skip lock,
  skip `session.json` load — loading can rewrite legacy files — skip
  startup snapshot save, skip show-listener). ACK with a client
  already attached → the probe hello already forwarded
  Show/OpenThread; launcher exits 0. Incompatible protocol → abort
  with a Vietnamese error, exit non-zero; never fall back while a
  daemon answered (double-polling). Probe absent/timeout → existing
  standalone path byte-for-byte. `--takeover` launches never probe.
  New `--standalone` flag: probe with `wants_snapshot:false`; ACK →
  refuse with message and exit; absent → standalone.
- D3. `--daemon` is the role flag: acquire lock, bind IPC, serve.
  Probe ACK → send show-probe (respecting `--hidden`: if `--hidden`
  also present, no-op exit) and exit 0; never fall through to a
  window. `--hidden`: unchanged in M1 (Wayland → daemon, X11 → hidden
  GUI). Linux autostart entry switches from `--hidden` to `--daemon`
  (`src/background.rs`, Linux only).
- D4. Socket: Unix `ctdozlite-ipc.sock` in the data dir (cwd after
  `data_dir::initialize`), mode `0600`, bound by the daemon only after
  it holds the flock (stale file unlink after lock, before bind).
  Deliberately distinct from the show socket `ctdozlite.sock` so an
  old build's `show\n` can never corrupt framing.
- D5. GUI process keeps `WORKER_TX: OnceLock<UnboundedSender<WorkerCmd>>`
  and `GuiTx` exactly as today. Remote install (in `ZaloGuiApp::new`,
  at the `spawn_session_worker` site): set `WORKER_TX` to a local
  tokio unbounded channel; a writer thread receives `WorkerCmd`,
  translates via `worker_cmd_to_wire`; `None` = drop and, except for
  the silent list (`PollMessages`, `PersistThreads`), inject a
  Vietnamese `StatusUpdate` toast via `GuiTx`. `spawn_session_worker`
  is not called; its `RefreshThreads`/`RequestQr` sends are skipped.
  GUI-local `event_tx` spawns (notes/stats) are untouched.
- D6. Daemon side: one bridge thread is the sole consumer of the
  daemon's `GuiEvent` rx. Per event: `Notifier::handle(&ev)` (signature
  change owned→ref), update snapshot cache, publish `KNOWN_THREADS`
  (and `VANISH_THREADS` if derivable from snapshot `Thread` fields —
  verify, else report), convert `&GuiEvent → WireEvent`, enqueue to
  the attached client writer. Writer queue bounded (256 frames /
  32 MiB): coalesce superseded `Threads` snapshots, never block the
  bridge thread; on overflow disconnect the slow client (it
  reconnects and re-snapshots). Bridge forwards `WireCmd` via the
  daemon's real `WORKER_TX`.
- D7. Notifications: daemon is the only OS banner/chime sender, always.
  Remote GUI sets `os_notify::set_os_banners_suppressed(true)` (new
  process-local flag checked at the top of `dispatch`), does not
  register the open callback, and does not spawn its own tray — all
  gated on remote mode. Call sounds (connecting, ringback, ringtone,
  busy, end) are daemon-owned in IPC mode too: the daemon plays them
  whether or not a viewer is attached (**amended** — the earlier
  attach suppression left an attached viewer silent, because the GUI
  played nothing, while the bridge consumer already saw every call
  event before forwarding). Single-process mode plays the same sounds
  from the GUI call handlers under the same sound/DND gates. The
  daemon call OS banner still sends. In-app GUI popups/toasts stay.
- D8. Epoch: add `account_manager::adopt_active_account(uin, epoch)`
  (sets `ACTIVE_UIN`/`ACCOUNT_EPOCH` without bump). GUI client adopts
  on `SnapshotBegin.account` and on every epoch-carrying `WireEvent`
  (helper `WireEvent::account_epoch()`) *before* injecting it into
  `GuiEvent`. Without this the GUI drops every remote event as stale.
- D9. Reconnect (GUI side): reader EOF → inject
  `StatusUpdate("MẤT KẾT NỐI…")`-style Vietnamese status once, writer
  thread keeps draining the local channel dropping sends with toast,
  and a connect loop retries 0.5s→1s→2s→5s cap with
  `Hello{wants_snapshot:true}` → fresh snapshot. No daemon respawn,
  no in-process promotion in M1.
- D10. `--logout` with a daemon ACK → refuse (exit non-zero,
  Vietnamese message) instead of deleting files under a running
  daemon. IPC logout is M2.
- D11. Remote gates in `gui.rs`: tray spawn, os_notify callback,
  GUI-local message-script runner, and startup identity sends are
  skipped when remote. Identity (`user_uin`/`is_logged_in`) is
  populated from the snapshot account — verify what the
  `StartupThreadsLoaded` handler sets; add the minimal override in
  that arm if needed. Direct SQLite writes from the GUI remain an
  accepted M1 risk (WAL + busy_timeout, as today). `PersistThreads`
  is dropped by the D5 translator, so no gui.rs gate is needed for it.
- D12. Secrets on the wire (`SendMessage` text, future login) cross a
  `0600` socket in a `0700` dir — same trust boundary as
  `session.json`. Never log frame payloads; log only message tag +
  length on decode errors.

## Frozen protocol (`src/ipc.rs`)

Framing: `u32` LE length + `serde_json` bytes, cap 32 MiB, one frame =
one `Envelope`. Decode error → log tag/length, reply
`Error{UnknownMessage}`, keep connection. Oversize length → close.

```rust
pub const PROTOCOL_V: u32 = 1;
pub const MAX_FRAME_BYTES: u32 = 32 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
pub struct Envelope<T> { pub v: u32, pub seq: u64, pub body: T }

#[derive(Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ClientMsg {
    Hello { protocol: u32, client_version: String, wants_snapshot: bool, open_thread: Option<String> },
    Cmd(WireCmd),
    Ping { nonce: u64 },
    Bye,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ServerMsg {
    HelloAck { protocol: u32, server_version: String, daemon_session: u64, next_seq: u64, client_attached: bool },
    SnapshotBegin { account: Option<AccountInfo>, total_threads: usize },
    SnapshotThread { thread: Thread },
    SnapshotEnd { seq: u64 },
    Event(WireEvent),
    ShowWindow,
    OpenThread { thread_id: String },
    Pong { nonce: u64 },
    Error { code: String, message: String }, // message: Vietnamese, user-visible
}

#[derive(Clone, Serialize, Deserialize)]
pub struct AccountInfo { pub uin: String, pub name: String, pub avatar: Option<String>,
    pub send2me_id: String, pub is_logged_in: bool, pub expired: bool, pub epoch: u64 }
```

Handshake rules (daemon accept loop):
- First frame must be `Hello` within 5 s, else close.
- `protocol != 1` → `Error{UnsupportedProtocol}` + close.
- `wants_snapshot:false` (probe): never attaches. Reply `HelloAck`
  (with `client_attached`), forward `ShowWindow`/`OpenThread` from
  the hello fields to the attached client if any, then expect
  `Bye`/EOF. `Cmd` on a probe connection is dropped.
- `wants_snapshot:true`: if a client is attached → forward
  Show/OpenThread from hello fields, reply `Error{Busy}`, close.
  Else attach: `HelloAck{client_attached:false}`, then
  `SnapshotBegin`, one `SnapshotThread` per cached thread,
  `SnapshotEnd{last_seq}`, then cached `FriendsLoaded` /
  `MuteSnapshotSynced` / `IncomingCall` events if present.
- `seq` is daemon→GUI monotonic, assigned by the bridge writer.

```rust
pub enum WireCmd {          // M1 allowlist; builder A verifies call payloads are plain
    RefreshThreads,                                      // worker.rs:634
    LoadLocalHistory { request: LocalHistoryRequest },   // worker.rs:641
    LoadGroupHistory { group_id: String, is_group: bool, have: usize, user_initiated: bool }, // :642
    SendMessage { to_id: String, text: String, is_group: bool }, // :656
    SendSeen { thread_id: String, last_msg_id: String, is_group: bool }, // :1006
    Logout,
    StartCall { .. }, AnswerCall { .. }, EndCall { .. },
    InviteGroupCallMembers { .. }, SetCallMediaState { .. }, // :787-805 if plain, else excluded+reported
}

pub enum WireEvent {        // M1 subset of GuiEvent
    Threads { kind: SnapshotKind, account: String, epoch: u64, threads: Vec<Thread> },
    FriendsLoaded { account: String, epoch: u64, ids: Vec<String> },
    MuteSnapshotSynced { account: String, epoch: u64, mute_map: HashMap<String, i64> },
    HistoryThreadsLoaded { threads: Vec<Thread>, account_uin: String, epoch: u64 },
    LocalHistoryLoaded { request: LocalHistoryRequest, thread: Option<Thread> },
    LoginSuccess { name: String, uin: String, avatar: Option<String> },
    LoginFailed(String), SessionExpired(String), SessionUnreachable(String), LoggedOut,
    MessageSent { client_message_id: String, thread_id: String, text: String, msg_id: String },
    AttachmentSent { thread_id: String, msg: ChatMessage },
    SendFailed { thread_id: String, text: String, error: String },
    MessageEdited { thread_id: String, old_msg_id: String, old_text: String, new_text: String, new_msg_id: String, new_ts: i64 },
    MessageDeleted { thread_id: String, msg_id: String, ts: i64 },
    MessageRecalled { thread_id: String, msg_id: String, ts: i64 },
    TypingEventsReceived(Vec<TypingEvent>), SeenEventsReceived(Vec<SeenEvent>),
    StatusUpdate(String),
    RefreshFinished { threads: usize, messages: usize, errors: Vec<String>, manual: bool },
    HistoryReachedStart { thread_id: String, account_uin: String },
    HistoryLoadFinished { thread_id: String, account_uin: String, completed: bool },
    HistoryStatusUpdate { text: String, account_uin: String },
    IncomingCall { call_id: i64, caller_id: String, caller_name: String, is_video: bool, is_group: bool },
    CallStateChanged(String), CallRejected { code: i64, reason: String },
}
pub enum SnapshotKind { Normal, Live, Sync, Startup } // → the 4 Threads* GuiEvent variants

impl WireEvent {
    pub fn from_gui_event(ev: &GuiEvent) -> Option<Self>;   // None = stays in-process
    pub fn into_gui_event(self) -> GuiEvent;
    pub fn account_epoch(&self) -> Option<(String, u64)>;
}
pub fn worker_cmd_to_wire(cmd: &WorkerCmd) -> Option<WireCmd>;
pub fn wire_cmd_to_worker(cmd: WireCmd) -> WorkerCmd;
pub fn probe_daemon(timeout: Duration) -> ProbeResult;
// ProbeResult::{Available, Busy, Incompatible, Absent} — probe uses wants_snapshot:false
```

Snapshot-vs-replay: attach always snapshots (M1). Replay ring buffer
is deferred. The GUI client accumulates `SnapshotThread` frames and
injects one `GuiEvent::StartupThreadsLoaded` (the variant the
in-process worker sends at boot) between Begin/End.

Transport: Unix only in M1. `daemon_endpoint()`/`bind_listener()`/
`connect()` with cfg type aliases; non-Unix: `connect` returns an
error so callers fall back to standalone. Path is
`ctdozlite-ipc.sock` relative to cwd (already the data dir).

## Ownership split (builders, in that order)

1. **transport** — `src/ipc.rs` (protocol, framing, Unix endpoint,
   conversions, probe, unit tests: pair roundtrip, oversize frame,
   split partial read, unknown-tag frame keeps connection).
   Derive-adds only: `LocalHistoryRequest`, `TypingEvent`,
   `SeenEvent`. `account_manager::adopt_active_account`. Visibility
   `pub(crate)` adjustments only where conversions require them
   (list them in the handoff). No logic changes elsewhere.
2. **daemon-owner** — new `src/gui/ipc_bridge.rs` (accept loop,
   cache, writer queue/coalescing, client slot, gui_attached flag);
   `src/gui/daemon.rs` (D1, D6, ring suppression, tray `set_state`
   wiring if trivial); `src/main.rs` (D2/D3/D10 ownership resolution,
   `--standalone`, remote passes a no-IO default `Session` — verify
   `Session` has one, else add a no-file-IO constructor in
   `src/session.rs` and say so); `src/single_instance.rs` only if a
   helper belongs there better than `ipc.rs` (justify); Linux
   autostart `--daemon` in `src/background.rs`.
3. **gui-client** — new `src/gui/ipc_client.rs` (D5 install, reader/
   writer/reconnect per D9, snapshot accumulation, D8 adopt calls,
   `ShowWindow`/`OpenThread` → existing `request_open_thread` +
   `leave_background_mode`); `src/gui.rs` (remote branch in `new()`
   via a new final `remote: bool` parameter — the only caller is
   `src/main.rs`, whose call-site line is gui-client's to edit; D7/D11
   gates); `src/os_notify.rs` suppressed flag (D7).

`ZaloGuiApp::new` gains the final `remote: bool` parameter in step 3;
step 2's main.rs must pass `false` placeholders compiled against the
pre-step-3 signature — sequence: transport merges first, then
daemon-owner and gui-client run in parallel on that base, integrator
merges. Daemon-owner does not touch the `ZaloGuiApp::new` call site;
gui-client owns that single line in `main.rs`.

## Verification matrix (integrator + independent verifier)

Unit: ipc framing/conversion tests; probe vs absent socket.
Live: (a) `--daemon` running, launch GUI → both processes alive,
snapshot renders, send text to send2me thread → daemon persists,
close GUI → daemon still banners; (b) second GUI launch → exits,
first window shows; (c) notification click while GUI attached →
`OpenThread` forwarded, correct conversation, daemon alive;
(d) kill daemon with GUI open → disconnected status, GUI stays
read-only; relaunch GUI → standalone works; (e) `--standalone` while
daemon runs → refused; (f) `--logout` while daemon runs → refused;
(g) standalone path (no daemon) unchanged.

## Appendix — Errata (IPC fix wave, on top of the M1 decisions above)

The decisions above stand. Where the implementation refined the frozen
sketch during the fix wave, this appendix is authoritative. The protocol
version stays `1`; the `Busy`/`UnsupportedProtocol` wire values are
unchanged.

- **A second `--daemon` never pops a window (D3 restated).** With a daemon
  ACK and no viewer attached, a bare `--daemon` (no `--open-thread`) exits
  silently: its probe show intent has no recipient, and it must not fall
  through to a visible remote viewer (autostart at login can race a daemon
  that is already up). `--daemon --open-thread X` does fall through as a
  remote viewer, so that conversation opens. The `--hidden`, `--logout` and
  `--standalone` refusals still come first.
- **`Hello.want_show` and `probe_daemon(timeout, open_thread, want_show)`.**
  `ClientMsg::Hello` gains `want_show: bool` (`#[serde(default)]`, so an
  older peer's hello without it reads as `false`, a silent probe). A bare probe
  (`wants_snapshot: false`, `want_show: false`, no `open_thread`) stays a
  silent no-op (e.g. `--daemon --hidden`, `--logout` checks) and never pops
  the attached window. The two show paths differ. On a probe
  (`wants_snapshot:false`), `probe_connection` in `src/gui/ipc_bridge.rs`
  only records pending intent when `want_show` is set and a client is
  attached (keeping a valid `open_thread` — non-empty and not `"0"` — as
  the target); the daemon loop in `src/gui/daemon.rs` then routes that
  intent through `request_show`: `OpenThread` if a valid thread is named,
  else `ShowWindow`, else spawning a GUI process when nobody is
  attached/reachable. A busy-attach hello (`wants_snapshot:true` while a
  client is already attached) takes the direct path instead: it forwards
  immediately via `forward_show` when `want_show` is set **or** a valid
  `open_thread` is named alone, then replies `Busy`. The probe helper mirrors the fields —
  `probe_daemon(timeout, open_thread, want_show)` with
  `timeout: Duration`, `open_thread` the optional thread id, and
  `want_show: bool` — sending a `wants_snapshot: false` hello carrying
  both. Result mapping (`Available`/`Busy`/`Incompatible`/`Absent`) is
  unchanged.
- **Adjacently tagged `WireEvent`.** `WireEvent` uses
  `#[serde(tag = "type", content = "c", rename_all = "snake_case")]`: the
  variant tag travels under `"type"` and its payload under `"c"`, so tuple
  variants (e.g. `StatusUpdate(String)`) survive nesting inside the
  internally tagged `ServerMsg::Event`. The Rust enum shape is the sketch
  above unchanged; only the JSON shape differs.
- **`RefreshThreads { manual }`.** `WireCmd::RefreshThreads` is a struct
  variant carrying `manual: bool` (`RefreshThreads{manual}`):
  `WorkerCmd::RefreshThreadsManual` maps to `manual: true` and background
  refreshes to `manual: false`, so the daemon's
  `RefreshFinished { manual }` reports viewer-triggered refreshes
  faithfully instead of always `false`.
- **`ERR_*` error-code constants.** `ServerMsg::Error` codes are named
  constants in `src/ipc.rs` (`ERR_BUSY`, `ERR_UNSUPPORTED_PROTOCOL`,
  `ERR_UNKNOWN_MESSAGE`) instead of scattered string literals. The
  `Busy`/`UnsupportedProtocol` wire values (`"Busy"`,
  `"UnsupportedProtocol"`) are unchanged. `ERR_UNKNOWN_MESSAGE`
  (`"UnknownMessage"`) already existed at `5b2193e`; what is new in the
  fix wave is the bridge replying with it on a recoverable decode failure
  while keeping the connection (reply-and-keep-sending) at its
  `ipc_bridge` sites. The bridge constructs/sends all three constants.
  The probe compares only `ERR_BUSY` (any other error code falls into its
  `Incompatible` catch-all); the client additionally treats
  `ERR_UNSUPPORTED_PROTOCOL` as terminal. `ERR_UNKNOWN_MESSAGE` is never
  compared: the client shows its message as a status update and keeps the
  connection.
- **`read_envelope` error contract.** Framing violations are fatal: an
  oversize length prefix yields `io::ErrorKind::InvalidInput` and the
  caller must close the connection. Payload decode failures are
  recoverable: malformed JSON or an unknown tag yields
  `io::ErrorKind::InvalidData`, the frame bytes have been consumed
  exactly, and the next frame still reads correctly (InvalidInput =
  fatal, InvalidData = recoverable). EOF (clean or truncated) surfaces
  as `UnexpectedEof` and is treated as a normal detach in both
  directions (`read_exact` cannot distinguish a clean frame-boundary
  EOF from a truncated frame).
- **Call-wave wire extensions (`CallVideoAu`, `SetCallDevices`,
  `CallParticipants`).** The call port adds three members to the frozen
  protocol: `WireEvent::CallVideoAu` (one encoded Annex-B H.264 access
  unit, base64 in `au_b64`, with `stream_key`, `keyframe`, `seq` and
  `ts`), `WireCmd::SetCallDevices` (mic/camera/speaker device names plus
  microphone gain percent) and `WireEvent::CallParticipants` (the
  uid-keyed group-call roster with per-participant speaking/video flags).
  `PROTOCOL_V` stays `1`: the daemon and the viewer are the same binary
  (same-binary lockstep), so both peers always carry every variant, and
  a mismatched pair is already refused at the `Hello`/probe handshake.
  A wire change that is not lockstep-safe must never silently bump the
  constant; it needs this ADR and the handshake revised first.
  `CallVideoAu` payloads are capped at the IPC boundary
  (`MAX_CALL_AU_BYTES` before base64, `MAX_CALL_AU_B64_CHARS` on the
  wire); oversize units are dropped whole, never split or truncated.
- **Errata — PR #240 fanout audit (skipped).** The call-fix audit item for
  PR #240 was assessed and skipped with no files changed: the media-side
  fanout API it expected does not exist in the merged tree (API mismatch),
  so there was no callable seam to wire against. Any future fanout change
  needs its own design and evidence rather than a drive-by edit here.
