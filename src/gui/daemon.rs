//! Headless background mode.
//!
//! Keeps the session polling and shows desktop notifications without creating a
//! window or a GL context, so the process that runs at login stays small. It
//! holds the single-instance lock like the GUI does and serves attached GUI
//! viewers over IPC (ADR 0005): showing the GUI forwards the request to the
//! attached viewer, or spawns a new GUI process, and this daemon keeps
//! running either way — it never exits to hand over.

use super::{GuiEvent, GuiTx};
use crate::session::Session;
use crate::single_instance::InstanceGuard;
use eframe::egui;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

/// How long the loop waits between flag checks. Worker events no longer wake
/// this loop: the IPC bridge consumer thread owns the event channel.
const IDLE_WAIT: Duration = Duration::from_secs(1);

/// A show intent is dropped after this many failed spawns, so a permanently
/// failing request cannot block newer ones behind it.
const MAX_SHOW_ATTEMPTS: u32 = 3;

/// Run the app without a window until the tray (or a second launch) asks for it.
///
/// The worker gets a plain egui context: headless needs no window or renderer.
pub fn run(session: Session, instance_guard: InstanceGuard) -> anyhow::Result<()> {
    let ctx = egui::Context::default();
    let (tx, rx) = mpsc::channel::<GuiEvent>();
    let gui_tx = GuiTx::new(tx, ctx.clone());

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let _runtime = runtime.enter();

    let settings = super::AppSettings::load();
    let notifier = Notifier {
        enabled: settings.enable_notifications,
        sound: settings.play_notification_sound,
        muted: settings.muted_threads,
        hidden: settings.hidden_threads,
        seen: HashMap::new(),
        primed: false,
        baseline_ts: 0,
        baselined: false,
        since_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0),
    };
    let show_requested = Arc::new(AtomicBool::new(false));
    let open_thread: Arc<std::sync::Mutex<Option<String>>> =
        Arc::new(std::sync::Mutex::new(None));
    {
        // Notification click: end the ring, remember the conversation, ask
        // for the window.
        let show = show_requested.clone();
        let clicked_thread = open_thread.clone();
        crate::os_notify::set_open_callback(move |tag| {
            stop_ringing();
            if let Some(tag) = tag {
                *clicked_thread
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(tag);
            }
            show.store(true, Ordering::Release);
        });
        register_banner_actions(show_requested.clone(), open_thread.clone());
    }
    let mut instance_guard = instance_guard;
    // The bridge is the sole consumer of the event channel and binds IPC only
    // now that the instance lock is held, so a stale socket is a dead daemon's.
    let initial_account = initial_account_info(&session);
    let bridge = super::ipc_bridge::start(rx, notifier, initial_account);
    // Serve the legacy show socket only when IPC bound: otherwise a spawned
    // GUI cannot attach and would re-latch through `notify_running` forever.
    if bridge.listener_bound() {
        let show_requested = show_requested.clone();
        instance_guard.spawn_show_listener(move || show_requested.store(true, Ordering::Release));
    } else {
        // No close API for the guard's bound socket, so unlink it:
        // `notify_running` then fails honestly instead of writing into a
        // backlog nobody serves.
        let _ = std::fs::remove_file(crate::single_instance::SOCKET_FILE);
    }
    #[cfg(target_os = "linux")]
    let mut tray_handle = super::tray::spawn_background(show_requested.clone());
    super::worker::spawn_session_worker(session, gui_tx, ctx);
    if let Some(tx) = super::WORKER_TX.get() {
        let _ = tx.send(super::WorkerCmd::RefreshThreads);
    }

    // Pending show intents with their first-seen time: the newest user request
    // wins, and one that keeps failing is rotated out (`MAX_SHOW_ATTEMPTS`).
    let mut probe_intent: Option<(Option<String>, Instant)> = None;
    let mut latch_intent: Option<(Option<String>, Instant)> = None;
    let mut failing: Option<((bool, Option<String>), u32)> = None;
    loop {
        let probe_show = bridge.pending_show();
        let latch_show = show_requested.load(Ordering::Acquire).then(|| {
            valid_open_thread(
                open_thread
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone(),
            )
        });
        let now = Instant::now();
        if probe_intent.as_ref().map(|(value, _)| value) != probe_show.as_ref() {
            probe_intent = probe_show.clone().map(|value| (value, now));
        }
        if latch_intent.as_ref().map(|(value, _)| value) != latch_show.as_ref() {
            latch_intent = latch_show.clone().map(|value| (value, now));
        }
        let from_probe = match (&probe_intent, &latch_intent) {
            (Some((_, probe_seen)), Some((_, latch_seen))) => probe_seen >= latch_seen,
            (probe_pending, latch_pending) => probe_pending.is_some() && latch_pending.is_none(),
        };
        let chosen = if from_probe {
            probe_show.clone()
        } else {
            latch_show
        };
        if let Some(thread) = chosen {
            // Forward to the viewer, else spawn a GUI; the daemon keeps
            // running and keeps the instance lock either way (D1).
            let shown = bridge.request_show(thread.as_deref()) || launch_gui(thread.clone());
            if shown {
                failing = None;
                if from_probe {
                    bridge.clear_pending_show(&probe_show);
                    probe_intent = None;
                } else {
                    let mut slot = open_thread
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if valid_open_thread(slot.clone()) == thread {
                        *slot = None;
                        show_requested.store(false, Ordering::Release);
                    }
                    latch_intent = None;
                }
            } else {
                let key = (from_probe, thread);
                let attempts = match &failing {
                    Some((failed, count)) if *failed == key => count + 1,
                    _ => {
                        crate::os_notify::notify(
                            "ctdozlite",
                            "Không mở được cửa sổ. Ứng dụng vẫn chạy nền.",
                        );
                        1
                    }
                };
                if attempts >= MAX_SHOW_ATTEMPTS {
                    if from_probe {
                        bridge.clear_pending_show(&probe_show);
                        probe_intent = None;
                    } else {
                        let mut slot = open_thread
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        if valid_open_thread(slot.clone()) == key.1 {
                            *slot = None;
                            show_requested.store(false, Ordering::Release);
                        }
                        latch_intent = None;
                    }
                    failing = None;
                } else {
                    failing = Some((key, attempts));
                }
            }
        } else {
            failing = None;
        }
        #[cfg(target_os = "linux")]
        if super::tray::take_quit_request() {
            break;
        }
        if !bridge.consumer_alive() {
            break;
        }
        #[cfg(target_os = "linux")]
        if let Some(tray) = tray_handle.as_mut() {
            tray.set_state(bridge.unread_total(), !bridge.client_attached());
        }
        std::thread::sleep(IDLE_WAIT);
        crate::mem_compact::trim_process_memory(false);
    }
    drop(instance_guard);
    Ok(())
}

/// Profile snapshot for the IPC `SnapshotBegin.account`, taken from the
/// session the daemon starts with. Secrets in `LoginInfo` are not copied.
fn initial_account_info(session: &Session) -> Option<crate::ipc::AccountInfo> {
    let login = session.login.as_ref()?;
    Some(crate::ipc::AccountInfo {
        uin: login.uin.clone(),
        name: login.display_name.clone(),
        avatar: (!login.avatar.is_empty()).then(|| login.avatar.clone()),
        send2me_id: login.send2me_id.clone(),
        is_logged_in: true,
        expired: session.expired_at.is_some(),
        epoch: crate::account_manager::account_epoch(),
    })
}

/// Normalize a pending open-thread target: empty/`"0"` ids name nothing.
fn valid_open_thread(thread: Option<String>) -> Option<String> {
    thread.filter(|id| !id.is_empty() && id != "0")
}

/// Start the normal (visible) GUI on this data folder, optionally opening
/// `thread` first. No `--takeover`: the GUI attaches over IPC as a lock-free
/// viewer (ADR 0005, D1/D2).
///
/// Returns whether the process could be started.
fn launch_gui(thread: Option<String>) -> bool {
    let mut command = std::process::Command::new(crate::background::launch_program());
    if let Ok(dir) = std::env::current_dir() {
        command.arg("--data-dir").arg(dir);
    }
    if let Some(thread) = thread {
        command.arg("--open-thread").arg(thread);
    }
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    match command.spawn() {
        Ok(_) => true,
        Err(err) => {
            crate::logger::log_error("gui::daemon::launch_gui", &err.to_string());
            false
        }
    }
}

/// Arm the OS-banner action callback for this process.
///
/// Non-default banner actions are executed here, in the daemon: a reply rides
/// the same show/open latch as a click, and answer/reject go straight to this
/// process's worker, so acting on a call from a banner never needs the GUI
/// process to be the actor.
///
/// Registration is deliberately not gated on notification settings or on
/// banner suppression: suppression only stops this process from *sending*
/// banners, and only banners actually sent can fire actions. The callback looks
/// `WORKER_TX` up when it runs, so it is armed before the worker exists.
fn register_banner_actions(
    show_requested: Arc<AtomicBool>,
    open_thread: Arc<std::sync::Mutex<Option<String>>>,
) {
    crate::os_notify::set_banner_action_callback(move |action| {
        use crate::os_notify::BannerAction;
        let call_command = banner_call_command(&action);
        match action {
            BannerAction::Reply { thread_id } => {
                *open_thread
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(thread_id);
                show_requested.store(true, Ordering::Release);
            }
            BannerAction::AnswerCall { .. } | BannerAction::RejectCall { .. } => {
                stop_ringing();
                if let (Some(tx), Some(command)) = (super::WORKER_TX.get(), call_command) {
                    let _ = tx.send(command);
                }
            }
        }
    });
}

/// The worker command a daemon-side call banner action executes.
///
/// Answer starts voice-only (`cam_start_off`) because the daemon has no camera
/// to probe. Reject reuses the in-app decline command for a ringing call
/// (`AnswerCall { accept: false }`), which is what the call engine expects
/// before the call is established; `EndCall` is for hanging up an established
/// call, which a ringing banner never represents.
fn banner_call_command(action: &crate::os_notify::BannerAction) -> Option<super::WorkerCmd> {
    use crate::os_notify::BannerAction;
    match action {
        BannerAction::AnswerCall { .. } => Some(super::WorkerCmd::AnswerCall {
            accept: true,
            cam_start_off: true,
        }),
        BannerAction::RejectCall { .. } => Some(super::WorkerCmd::AnswerCall {
            accept: false,
            cam_start_off: false,
        }),
        BannerAction::Reply { .. } => None,
    }
}

/// Generation of the call ring: a new ring invalidates the previous one.
static RING_GENERATION: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Ring for an incoming call until the call state changes. Also called by
/// the IPC bridge when the last viewer detaches mid-call (the viewer rung
/// in-app, so the daemon ring resumes on detach).
pub(super) fn start_ringing() {
    let generation = RING_GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
    let spawned = std::thread::Builder::new()
        .name("os-call-ring".into())
        .spawn(move || {
            while RING_GENERATION.load(Ordering::Acquire) == generation {
                crate::media::play_notification_chime();
                for _ in 0..30 {
                    if RING_GENERATION.load(Ordering::Acquire) != generation {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        });
    if let Err(err) = spawned {
        crate::logger::log_error("gui::daemon::ring", &err.to_string());
    }
}

/// Stop the ring once the call is no longer incoming. Also called by the
/// IPC bridge when a viewer attaches (it rings in-app from then on).
pub(super) fn stop_ringing() {
    RING_GENERATION.fetch_add(1, Ordering::AcqRel);
}

/// Turns worker events into desktop notifications. Owned by the IPC bridge
/// consumer thread, which calls `handle` per event before caching/forwarding.
pub(super) struct Notifier {
    enabled: bool,
    /// Whether a notification may play a sound.
    sound: bool,
    /// Thread mutes saved in the settings, by thread id, as an expiry time.
    muted: HashMap<String, i64>,
    /// Hidden conversations: their banners never show name or content.
    hidden: std::collections::HashSet<String>,
    /// Last message timestamp seen per thread, to notify once per new message.
    ///
    /// A timestamp, not a message id: the same message can appear under a local
    /// id in one snapshot and its server id in the next, which would notify
    /// again every time.
    seen: HashMap<String, i64>,
    /// Whether the first snapshot has been recorded. Startup unread history is
    /// not news, so it only fills `seen` and `baseline_ts`.
    primed: bool,
    /// Newest message timestamp seen at priming (server time, so no clock
    /// skew): anything at or below it is startup catch-up.
    baseline_ts: i64,
    /// Whether a message was actually seen at priming. A summary-only snapshot
    /// has none, and must not prime the notifier with an empty baseline.
    baselined: bool,
    /// Local clock at daemon start, in Unix ms.
    ///
    /// A second filter on top of the baseline, because startup snapshots are
    /// partial: a thread hydrated later can carry a message newer than the
    /// baseline yet long past. The five-minute margin absorbs ordinary clock
    /// skew; a badly wrong local clock would suppress notifications, which is
    /// why the baseline is checked too.
    since_ms: i64,
}

impl Notifier {
    /// Whether incoming calls should ring audibly (notifications and sound
    /// both on). The IPC bridge snapshots this at startup to resume a daemon
    /// ring when the last viewer detaches mid-call.
    pub(super) fn ring_enabled(&self) -> bool {
        self.enabled && self.sound
    }

    pub(super) fn handle(&mut self, event: &GuiEvent) {
        match event {
            GuiEvent::ThreadsUpdated { threads, .. }
            | GuiEvent::LiveThreadsUpdated { threads, .. }
            | GuiEvent::SyncThreadsUpdated { threads, .. }
            | GuiEvent::StartupThreadsLoaded { threads, .. } => self.on_snapshot(threads),
            GuiEvent::IncomingCall {
                call_id,
                caller_id,
                caller_name,
                is_video,
                ..
            } => {
                if self.enabled {
                    // Ring unless a viewer is attached and rings in-app; the
                    // OS call banner still sends (ADR 0005, D7).
                    if self.sound && !super::ipc_bridge::gui_attached() {
                        start_ringing();
                    }
                    let is_video = *is_video;
                    let kind = if is_video { "gọi video" } else { "gọi thoại" };
                    crate::os_notify::notify_call_tagged(
                        &format!("Cuộc {kind} đến từ {caller_name}"),
                        &format!("Mở ctdozlite để trả lời cuộc {kind}."),
                        *call_id,
                        caller_id,
                    );
                }
            }
            GuiEvent::SessionExpired(_) => crate::os_notify::notify(
                "ctdozlite",
                "Phiên đăng nhập đã hết hạn. Mở ctdozlite để đăng nhập lại.",
            ),
            GuiEvent::CallStateChanged(_) | GuiEvent::CallRejected { .. } => stop_ringing(),
            _ => {}
        }
    }

    fn on_snapshot(&mut self, threads: &[crate::chat::Thread]) {
        let now = crate::login::unix_now();
        let mut banners: Vec<(String, String, Option<String>)> = Vec::new();
        for thread in threads {
            let Some(last) = thread.messages.last() else {
                continue;
            };
            // Raw wire timestamps: normalize before comparing.
            let last_ts = crate::clock::normalize_ts_ms(last.ts);
            if !self.primed {
                // Startup replay is baseline, not news; outgoing echoes carry
                // the local clock and a summary-only snapshot must not prime.
                if !last.is_outgoing {
                    self.baseline_ts = self.baseline_ts.max(last_ts);
                    self.seen.insert(thread.id.clone(), last_ts);
                    self.baselined = true;
                }
                continue;
            }
            if last.is_outgoing {
                continue;
            }
            // Keep the per-thread floor monotone; snapshots are partial.
            let previous = self.seen.get(&thread.id).copied();
            let floor = previous.unwrap_or(self.baseline_ts);
            self.seen.insert(thread.id.clone(), floor.max(last_ts));
            // First-seen threads are judged against the baseline too, so a
            // brand-new conversation still notifies; no timestamp = fresh.
            if last_ts > 0 && last_ts <= floor {
                continue;
            }
            // Partial startup snapshots: anything well before daemon start is
            // catch-up, whatever the baseline.
            if last_ts > 0 && self.since_ms > 0 && last_ts < self.since_ms - 300_000 {
                continue;
            }
            if last.kind == crate::message_model::MessageKind::System
                || !last.unread_policy.counts_unread()
            {
                continue;
            }
            if crate::unread::is_thread_muted(&self.muted, thread, now) {
                continue;
            }
            if self.hidden.contains(&thread.id) {
                banners.push((
                    "ctdozlite".to_owned(),
                    "Bạn có thông báo mới".to_owned(),
                    None,
                ));
                continue;
            }
            let body = if last.text.trim().is_empty() {
                "Tin nhắn mới".to_owned()
            } else {
                crate::os_notify::compact_text(&last.text, 120)
            };
            banners.push((thread.name.clone(), body, Some(thread.id.clone())));
        }
        if self.baselined {
            self.primed = true;
        }
        if self.enabled && !banners.is_empty() {
            if self.sound {
                crate::media::play_notification_chime();
            }
            crate::os_notify::notify_chat_batch_tagged(&banners);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::os_notify::BannerAction;

    #[test]
    fn banner_call_actions_map_to_daemon_worker_commands() {
        match banner_call_command(&BannerAction::AnswerCall {
            call_id: 7,
            caller_id: "42".to_owned(),
        }) {
            Some(crate::gui::WorkerCmd::AnswerCall {
                accept: true,
                cam_start_off: true,
            }) => {}
            _ => panic!("answer must map to AnswerCall{{accept:true, cam_start_off:true}}"),
        }
        match banner_call_command(&BannerAction::RejectCall {
            call_id: 7,
            caller_id: "42".to_owned(),
        }) {
            Some(crate::gui::WorkerCmd::AnswerCall {
                accept: false,
                cam_start_off: false,
            }) => {}
            _ => panic!("reject must map to AnswerCall{{accept:false, cam_start_off:false}}"),
        }
        assert!(banner_call_command(&BannerAction::Reply {
            thread_id: "42".to_owned()
        })
        .is_none());
    }
}
