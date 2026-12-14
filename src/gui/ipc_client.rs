//! Remote GUI client (ADR 0005, D5/D8/D9): the GUI process keeps the usual
//! `WORKER_TX`/`GuiTx` surface, but `WorkerCmd`s are forwarded to the daemon
//! over IPC instead of a session worker spawned in this process.
//!
//! A manager thread owns the connection lifecycle (connect, `Hello`, writer,
//! ping, reconnect with backoff); a reader thread per connection turns
//! `ServerMsg` frames back into `GuiEvent`s. This module never spawns a
//! daemon and never falls back to an in-process worker (M1).

use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

use eframe::egui;

use crate::account_manager;
use crate::ipc::{self, ClientMsg, Envelope, ServerMsg};

use super::worker::WORKER_TX;
use super::{leave_background_mode, request_open_thread, GuiEvent, GuiTx, WorkerCmd};

/// Idle time after which the writer sends `Ping` so a wedged peer is noticed.
const PING_AFTER_IDLE: Duration = Duration::from_secs(20);
/// Manager poll slice while connected; disconnect notices land within this.
const POLL_SLICE: Duration = Duration::from_millis(100);

/// Shown once per lost connection (D9).
const DISCONNECTED_MSG: &str = "Mất kết nối với tiến trình nền. Đang thử kết nối lại…";
/// Shown when a command is dropped because no daemon is reachable (D5).
const DROPPED_MSG: &str = "Không gửi được lệnh: chưa kết nối với tiến trình nền.";

/// Why a connection's reader ended.
enum Disc {
    /// EOF or transport error: reconnect with backoff.
    Lost,
    /// Another GUI claimed the daemon first: stop, do not reconnect (race only).
    Busy,
}

/// Commands dropped silently everywhere (D5 silent list).
fn is_silent(cmd: &WorkerCmd) -> bool {
    matches!(
        cmd,
        WorkerCmd::PollMessages { .. } | WorkerCmd::PersistThreads { .. }
    )
}

/// Drop a command that cannot reach the daemon, toasting unless it is silent.
fn drop_cmd(gui_tx: &GuiTx, cmd: &WorkerCmd) {
    if !is_silent(cmd) {
        let _ = gui_tx.send(GuiEvent::StatusUpdate(DROPPED_MSG.to_string()));
    }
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

    // Pump the tokio channel onto a blocking std channel so the manager can
    // use `recv_timeout` (idle pings, backoff drains) without a runtime.
    let (pump_tx, pump_rx) = std::sync::mpsc::channel::<WorkerCmd>();
    if let Err(err) = std::thread::Builder::new()
        .name("zalo-ipc-pump".into())
        .spawn(move || {
            while let Some(cmd) = cmd_rx.blocking_recv() {
                if pump_tx.send(cmd).is_err() {
                    break;
                }
            }
        })
    {
        crate::logger::log_error("gui::ipc_client::install", &err.to_string());
        return;
    }

    if let Err(err) = std::thread::Builder::new()
        .name("zalo-ipc-client".into())
        .spawn(move || manager_loop(pump_rx, gui_tx, ctx))
    {
        crate::logger::log_error("gui::ipc_client::install", &err.to_string());
    }
}

/// Drain commands for `dur`, dropping each (with toast unless silent).
fn drain_for(rx: &Receiver<WorkerCmd>, gui_tx: &GuiTx, dur: Duration) {
    let deadline = Instant::now() + dur;
    loop {
        let remain = deadline.saturating_duration_since(Instant::now());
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
fn manager_loop(rx: Receiver<WorkerCmd>, gui_tx: GuiTx, ctx: egui::Context) {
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

    'outer: loop {
        if stopped {
            // Busy stop: keep draining the local channel dropping sends.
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

        let hello = Envelope {
            v: ipc::PROTOCOL_V,
            seq,
            body: ClientMsg::Hello {
                protocol: ipc::PROTOCOL_V,
                client_version: env!("CARGO_PKG_VERSION").to_string(),
                wants_snapshot: true,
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
        // A fresh hello resets the backoff ladder; a loss restarts it.
        backoff_idx = 0;

        let (disc_tx, disc_rx) = std::sync::mpsc::channel::<Disc>();
        let reader_tx = gui_tx.clone();
        let reader_ctx = ctx.clone();
        if let Err(err) = std::thread::Builder::new()
            .name("zalo-ipc-reader".into())
            .spawn(move || reader_loop(stream, reader_tx, reader_ctx, disc_tx))
        {
            crate::logger::log_error("gui::ipc_client", &err.to_string());
            let _ = write_half.shutdown(std::net::Shutdown::Both);
            drain_for(&rx, &gui_tx, backoffs[backoff_idx]);
            continue 'outer;
        }

        let mut idle = Duration::ZERO;
        'conn: loop {
            match disc_rx.try_recv() {
                Ok(Disc::Busy) => {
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

            match rx.recv_timeout(POLL_SLICE) {
                Ok(cmd) => {
                    idle = Duration::ZERO;
                    let write_err = match ipc::worker_cmd_to_wire(&cmd) {
                        Some(wire) => {
                            let frame = Envelope {
                                v: ipc::PROTOCOL_V,
                                seq,
                                body: ClientMsg::Cmd(wire),
                            };
                            seq += 1;
                            ipc::write_envelope(&mut write_half, &frame).is_err()
                        }
                        None => {
                            drop_cmd(&gui_tx, &cmd);
                            false
                        }
                    };
                    if write_err {
                        let _ = gui_tx.send(GuiEvent::StatusUpdate(DISCONNECTED_MSG.to_string()));
                        let _ = write_half.shutdown(std::net::Shutdown::Both);
                        break 'conn;
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    idle += POLL_SLICE;
                    if idle >= PING_AFTER_IDLE {
                        idle = Duration::ZERO;
                        let frame = Envelope {
                            v: ipc::PROTOCOL_V,
                            seq,
                            body: ClientMsg::Ping { nonce },
                        };
                        nonce += 1;
                        seq += 1;
                        if ipc::write_envelope(&mut write_half, &frame).is_err() {
                            let _ =
                                gui_tx.send(GuiEvent::StatusUpdate(DISCONNECTED_MSG.to_string()));
                            let _ = write_half.shutdown(std::net::Shutdown::Both);
                            break 'conn;
                        }
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    // Pump thread ended (app shutting down): end quietly.
                    let _ = write_half.shutdown(std::net::Shutdown::Both);
                    return;
                }
            }
        }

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
    gui_tx: GuiTx,
    ctx: egui::Context,
    disc_tx: Sender<Disc>,
) {
    let mut pending_account: Option<ipc::AccountInfo> = None;
    let mut pending_threads: Vec<crate::chat::Thread> = Vec::new();

    loop {
        match ipc::read_envelope::<ServerMsg>(&mut stream) {
            Ok(frame) => match frame.body {
                ServerMsg::HelloAck { .. } => {}
                ServerMsg::SnapshotBegin { account, .. } => {
                    pending_threads.clear();
                    if let Some(acc) = &account {
                        account_manager::adopt_active_account(&acc.uin, acc.epoch);
                    }
                    pending_account = account;
                }
                ServerMsg::SnapshotThread { thread } => pending_threads.push(thread),
                ServerMsg::SnapshotEnd { .. } => {
                    let (account, epoch) = match &pending_account {
                        Some(acc) => (acc.uin.clone(), acc.epoch),
                        None => (String::new(), account_manager::account_epoch()),
                    };
                    let threads = std::mem::take(&mut pending_threads);
                    let _ = gui_tx.send(GuiEvent::StartupThreadsLoaded {
                        account,
                        epoch,
                        threads,
                    });
                }
                ServerMsg::Event(wire) => {
                    if let Some((uin, epoch)) = wire.account_epoch() {
                        account_manager::adopt_active_account(&uin, epoch);
                    }
                    let _ = gui_tx.send(wire.into_gui_event());
                }
                ServerMsg::ShowWindow => leave_background_mode(&ctx),
                ServerMsg::OpenThread { thread_id } => {
                    request_open_thread(thread_id);
                    leave_background_mode(&ctx);
                }
                ServerMsg::Pong { .. } => {}
                ServerMsg::Error { code, message } => {
                    let _ = gui_tx.send(GuiEvent::StatusUpdate(message));
                    if code == "Busy" {
                        let _ = disc_tx.send(Disc::Busy);
                        return;
                    }
                }
            },
            Err(err) => {
                // Clean EOF at a frame boundary surfaces as UnexpectedEof
                // from `read_exact`; that is a normal detach, not an error.
                // Never log frame payloads (D12); the error kind is enough.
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
