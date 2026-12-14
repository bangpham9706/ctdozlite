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
use std::time::Duration;

/// How long the loop waits between flag checks. Worker events no longer wake
/// this loop: the IPC bridge consumer thread owns the event channel.
const IDLE_WAIT: Duration = Duration::from_secs(1);

/// Run the app without a window until the tray (or a second launch) asks for it.
pub fn run(session: Session, instance_guard: InstanceGuard) -> anyhow::Result<()> {
    // A plain egui context: the worker only uses it to request repaints and to
    // reach the UI channel, which needs no window and no renderer.
    let ctx = egui::Context::default();
    let (tx, rx) = mpsc::channel::<GuiEvent>();
    let gui_tx = GuiTx::new(tx, ctx.clone());

    let runtime = tokio::runtime::Builder::new_multi_thread()
        // Nothing on screen to keep fluid: one worker is enough for polling.
        .worker_threads(1)
        .enable_all()
        .build()?;
    // Keeps the runtime alive for the worker; the loop below stays synchronous.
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
    // Conversation the clicked banner was about, opened by the new GUI.
    let open_thread: Arc<std::sync::Mutex<Option<String>>> =
        Arc::new(std::sync::Mutex::new(None));
    {
        // Activating a notification asks for the window (forwarded to an
        // attached viewer, or a new GUI process), like the tray does, and
        // ends the ring: the user has seen the call.
        let show = show_requested.clone();
        let open_thread = open_thread.clone();
        crate::os_notify::set_open_callback(move |tag| {
            stop_ringing();
            if let Some(tag) = tag {
                *open_thread
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(tag);
            }
            show.store(true, Ordering::Release);
        });
    }
    let mut instance_guard = instance_guard;
    // The bridge takes over the event channel (sole consumer): it runs the
    // notifier, maintains the snapshot cache and watch-lists, and serves GUI
    // viewers over IPC. Binding happens here, after the caller has taken the
    // instance lock, so a stale socket file can only be a dead daemon's.
    let initial_account = initial_account_info(&session);
    let bridge = super::ipc_bridge::start(rx, notifier, initial_account);
    // A second launch writes its "show" request to the legacy socket; without
    // this listener the request would go nowhere and the GUI would never open.
    // Register it only when the IPC listener bound: without IPC a GUI spawned
    // from this latch cannot attach as a viewer and falls back to
    // `notify_running`, re-latching the show request about once a second
    // forever. With IPC bound the spawned GUI attaches lock-free instead.
    if bridge.listener_bound() {
        let show_requested = show_requested.clone();
        instance_guard.spawn_show_listener(move || show_requested.store(true, Ordering::Release));
    }
    // The tray is the Linux tray (ksni). On Windows the GUI's own tray is the
    // place to open or quit, reached by launching the app again.
    #[cfg(target_os = "linux")]
    let mut tray_handle = super::tray::spawn_background(show_requested.clone());
    super::worker::spawn_session_worker(session, gui_tx, ctx);
    if let Some(tx) = super::WORKER_TX.get() {
        let _ = tx.send(super::WorkerCmd::RefreshThreads);
    }

    // Target of the last failure toast, so a request that keeps failing is
    // not re-notified every tick while it waits for a successful retry.
    let mut show_failure_for: Option<Option<String>> = None;
    loop {
        // Show requests arrive from two sources, both peeked (never taken)
        // until one succeeds: the tray/banner/show-socket latch with its
        // `open_thread`, and a probe's recorded `want_show` intent.
        let probe_show = bridge.pending_show();
        let latch_requested = show_requested.load(Ordering::Acquire);
        if probe_show.is_some() || latch_requested {
            // Show: forward to the attached viewer when there is one; else
            // spawn a GUI process on the conversation the banner was about.
            // The daemon keeps running and keeps the instance lock either way.
            let from_probe = probe_show.is_some();
            let thread = if from_probe {
                probe_show.clone().unwrap_or(None)
            } else {
                valid_open_thread(
                    open_thread
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .clone(),
                )
            };
            let shown = bridge.request_show(thread.as_deref()) || launch_gui(thread.clone());
            if shown {
                show_failure_for = None;
                if from_probe {
                    // Only the probe source was consumed; a latched tray
                    // request is separate and is handled next tick.
                    bridge.clear_pending_show(&probe_show);
                } else {
                    // Clear the latch and its thread only now that the show
                    // succeeded, and only if no newer request replaced the
                    // target meanwhile (the store happens under the lock, so
                    // a concurrent callback cannot lose its own latch).
                    let mut slot = open_thread
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if valid_open_thread(slot.clone()) == thread {
                        *slot = None;
                        show_requested.store(false, Ordering::Release);
                    }
                }
            } else if show_failure_for != Some(thread.clone()) {
                show_failure_for = Some(thread);
                crate::os_notify::notify(
                    "ctdozlite",
                    "Không mở được cửa sổ. Ứng dụng vẫn chạy nền.",
                );
            }
            // On failure both sources stay pending for the next tick.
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
        // Nothing is drawn here, so anything that became free goes back to the OS.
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
/// `thread` first.
///
/// Returns whether the process could be started.
fn launch_gui(thread: Option<String>) -> bool {
    let mut command = std::process::Command::new(crate::background::launch_program());
    // No `--takeover`: the daemon keeps the instance lock and this GUI
    // attaches over IPC as a lock-free viewer (ADR 0005, D1/D2).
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
                // Small steps, so a call that ends stops the ring at once.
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
                caller_name,
                is_video,
                ..
            } => {
                if self.enabled {
                    // Ring like an incoming call, not like a chat message —
                    // unless a GUI viewer is attached and rings in-app; the
                    // OS call banner below still sends (ADR 0005, D7).
                    if self.sound && !super::ipc_bridge::gui_attached() {
                        start_ringing();
                    }
                    let is_video = *is_video;
                    let kind = if is_video { "gọi video" } else { "gọi thoại" };
                    crate::os_notify::notify(
                        &format!("Cuộc {kind} đến từ {caller_name}"),
                        &format!("Mở ctdozlite để trả lời cuộc {kind}."),
                    );
                }
            }
            GuiEvent::SessionExpired(_) => crate::os_notify::notify(
                "ctdozlite",
                "Phiên đăng nhập đã hết hạn. Mở ctdozlite để đăng nhập lại.",
            ),
            // The call is no longer ringing: answer, reject or hang-up all end it.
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
            // Stored timestamps are raw wire values: normalize before comparing
            // them with each other (some payloads use seconds).
            let last_ts = crate::clock::normalize_ts_ms(last.ts);
            if !self.primed {
                // Startup replays the history: everything here is baseline.
                // Outgoing local echoes carry the local clock, so they are not
                // part of it. A summary-only snapshot has no messages at all and
                // must not prime anything (baseline would stay 0).
                if !last.is_outgoing {
                    self.baseline_ts = self.baseline_ts.max(last_ts);
                    self.seen.insert(thread.id.clone(), last_ts);
                    self.baselined = true;
                }
                continue;
            }
            // Outgoing local echoes carry the local clock, not server time: they
            // must not raise the floor or a reply stamped behind it is dropped.
            if last.is_outgoing {
                continue;
            }
            // Newest message timestamp known for this thread, kept monotone:
            // snapshots are partial, so an older one must not lower it.
            let previous = self.seen.get(&thread.id).copied();
            let floor = previous.unwrap_or(self.baseline_ts);
            self.seen.insert(thread.id.clone(), floor.max(last_ts));
            // A first-seen thread is judged against the baseline too, so the
            // first message of a brand-new conversation still notifies. A
            // message without a timestamp is treated as fresh.
            if last_ts > 0 && last_ts <= floor {
                continue;
            }
            // Startup snapshots are partial, so the baseline alone is not
            // enough: anything well before this daemon started is catch-up.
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
            // A hidden conversation stays hidden even in a banner.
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
            // The GUI chimes for chat alerts too; one chime per batch.
            if self.sound {
                crate::media::play_notification_chime();
            }
            crate::os_notify::notify_chat_batch_tagged(&banners);
        }
    }
}
