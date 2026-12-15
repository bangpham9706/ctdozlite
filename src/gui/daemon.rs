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
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

/// How long the loop waits between flag checks. Worker events no longer wake
/// this loop: the IPC bridge consumer thread owns the event channel.
const IDLE_WAIT: Duration = Duration::from_secs(1);

/// A show intent is dropped after this many failed spawns, so a permanently
/// failing request cannot block newer ones behind it.
const MAX_SHOW_ATTEMPTS: u32 = 3;

/// DND expiry shared by the daemon loop, the tray thread and the bridge
/// consumer thread that owns [`Notifier`], so a tray toggle or a synced pref
/// applies to the very next notification decision.
static SHARED_DND_UNTIL: AtomicI64 = AtomicI64::new(0);

/// Whether a DND expiry suppresses notifications at `now_unix`.
fn dnd_expiry_active(dnd_until: i64, now_unix: i64) -> bool {
    dnd_until > now_unix
}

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
    let now_s = crate::login::unix_now();
    let initial_dnd = if settings.dnd_active_at(now_s) {
        settings.dnd_until
    } else {
        0
    };
    SHARED_DND_UNTIL.store(initial_dnd, Ordering::Release);
    let notifier = Notifier {
        enabled: settings.enable_notifications,
        sound: settings.play_notification_sound,
        muted: settings.muted_threads,
        hidden: settings.hidden_threads,
        preview_hidden: settings.preview_hidden_threads.clone(),
        dnd_until: initial_dnd,
        prefs_epoch: 0,
        locked_mask: false,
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
        {
            let now_s = crate::login::unix_now();
            let mut dnd_until = SHARED_DND_UNTIL.load(Ordering::Acquire);
            if super::tray::take_dnd_toggle_request() {
                dnd_until = if dnd_expiry_active(dnd_until, now_s) {
                    0
                } else {
                    now_s + 3600
                };
                SHARED_DND_UNTIL.store(dnd_until, Ordering::Release);
                persist_dnd_until(dnd_until);
            }
            if dnd_until != 0 && !dnd_expiry_active(dnd_until, now_s) {
                dnd_until = 0;
                SHARED_DND_UNTIL.store(0, Ordering::Release);
                persist_dnd_until(0);
            }
            if let Some(tray) = tray_handle.as_mut() {
                tray.set_state(
                    bridge.unread_total(),
                    !bridge.client_attached(),
                    dnd_expiry_active(dnd_until, now_s),
                );
            }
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

/// Persist a tray-toggled DND expiry into `app_settings.json` (load, set,
/// save) so other processes and daemon restarts see the same value.
#[cfg(target_os = "linux")]
fn persist_dnd_until(dnd_until: i64) {
    let mut settings = super::AppSettings::load();
    settings.dnd_until = dnd_until;
    settings.save();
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
    /// Hidden conversations: their banners never show name or content, but
    /// keep the thread-id tag so a click opens the right conversation.
    hidden: HashSet<String>,
    /// Preview-hidden conversations: banners show the thread name with a
    /// generic body (no message text) and keep the thread-id tag.
    preview_hidden: HashSet<String>,
    /// Global DND expiry in unix seconds; 0 = off. Checked before every other
    /// banner/sound decision in this notifier.
    dnd_until: i64,
    /// Highest `SyncDaemonPrefs` epoch applied; older syncs are ignored.
    prefs_epoch: u64,
    /// App locked with notification hiding on: banners keep the tag but mask
    /// name and text.
    locked_mask: bool,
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
        self.enabled
            && self.sound
            && !dnd_expiry_active(
                SHARED_DND_UNTIL.load(Ordering::Acquire),
                crate::login::unix_now(),
            )
    }

    /// Apply one `SyncDaemonPrefs` payload. Returns false for a stale epoch,
    /// which is dropped so an old snapshot cannot undo newer prefs.
    pub(super) fn apply_prefs(&mut self, prefs: DaemonPrefs) -> bool {
        if prefs.epoch < self.prefs_epoch {
            return false;
        }
        self.prefs_epoch = prefs.epoch;
        self.enabled = prefs.enable_notifications;
        self.sound = prefs.sound;
        self.muted = prefs.muted_threads;
        self.hidden = prefs.hidden_threads;
        self.preview_hidden = prefs.preview_hidden_threads;
        self.locked_mask = prefs.app_locked && prefs.hide_when_locked;
        self.dnd_until = prefs.dnd_until;
        SHARED_DND_UNTIL.store(self.dnd_until, Ordering::Release);
        let _ = self.dnd_active_at(crate::login::unix_now());
        true
    }

    /// Whether DND is active at `now_unix`. The shared expiry wins, so a tray
    /// toggle or synced pref applies immediately; an expired value clears
    /// itself instead of suppressing forever.
    fn dnd_active_at(&mut self, now_unix: i64) -> bool {
        let shared = SHARED_DND_UNTIL.load(Ordering::Acquire);
        if shared != self.dnd_until {
            self.dnd_until = shared;
        }
        if self.dnd_until != 0 && !dnd_expiry_active(self.dnd_until, now_unix) {
            self.dnd_until = 0;
            SHARED_DND_UNTIL.store(0, Ordering::Release);
        }
        dnd_expiry_active(self.dnd_until, now_unix)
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
                if self.enabled && !self.dnd_active_at(crate::login::unix_now()) {
                    // Ring unless a viewer is attached and rings in-app; the
                    // OS call banner still sends (ADR 0005, D7).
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
            GuiEvent::CallStateChanged(_) | GuiEvent::CallRejected { .. } => stop_ringing(),
            _ => {}
        }
    }

    fn on_snapshot(&mut self, threads: &[crate::chat::Thread]) {
        let banners = self.collect_banners(threads, crate::login::unix_now());
        if self.enabled && !banners.is_empty() {
            if self.sound {
                crate::media::play_notification_chime();
            }
            crate::os_notify::notify_chat_batch_tagged(&banners);
        }
    }

    /// Build the chat banners for one snapshot, applying every suppression in
    /// order (DND first) while still advancing the seen/baseline bookkeeping.
    fn collect_banners(
        &mut self,
        threads: &[crate::chat::Thread],
        now: i64,
    ) -> Vec<(String, String, Option<String>)> {
        let dnd_active = self.dnd_active_at(now);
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
            if dnd_active {
                continue;
            }
            if crate::unread::is_thread_muted(&self.muted, thread, now) {
                continue;
            }
            if self.hidden.contains(&thread.id) {
                banners.push((
                    "ctdozlite".to_owned(),
                    super::PREVIEW_HIDDEN_BODY.to_owned(),
                    Some(thread.id.clone()),
                ));
                continue;
            }
            let body = if last.text.trim().is_empty() {
                "Tin nhắn mới".to_owned()
            } else {
                crate::os_notify::compact_text(&last.text, 120)
            };
            banners.push(super::chat_banner_payload(
                &thread.name,
                &body,
                &thread.id,
                self.locked_mask,
                self.preview_hidden.contains(&thread.id),
            ));
        }
        if self.baselined {
            self.primed = true;
        }
        banners
    }
}

/// The subset of a `SyncDaemonPrefs` payload that the daemon notifier applies.
///
/// Field-for-field with the wire spec for these entries so the bridge can fill
/// it straight from `WireCmd::SyncDaemonPrefs`; the tray bubble mode and
/// privacy blockers stay with the bridge/worker, which own those behaviors.
#[derive(Debug, Clone)]
pub(super) struct DaemonPrefs {
    epoch: u64,
    enable_notifications: bool,
    sound: bool,
    muted_threads: HashMap<String, i64>,
    hidden_threads: HashSet<String>,
    preview_hidden_threads: HashSet<String>,
    app_locked: bool,
    hide_when_locked: bool,
    dnd_until: i64,
}

impl DaemonPrefs {
    fn from_wire(cmd: &crate::ipc::WireCmd) -> Option<Self> {
        let crate::ipc::WireCmd::SyncDaemonPrefs {
            epoch,
            enable_notifications,
            sound,
            muted_threads,
            hidden_threads,
            preview_hidden_threads,
            app_locked,
            hide_when_locked,
            dnd_until,
            ..
        } = cmd
        else {
            return None;
        };
        Some(Self {
            epoch: *epoch,
            enable_notifications: *enable_notifications,
            sound: *sound,
            muted_threads: muted_threads.clone(),
            hidden_threads: hidden_threads.clone(),
            preview_hidden_threads: preview_hidden_threads.clone(),
            app_locked: *app_locked,
            hide_when_locked: *hide_when_locked,
            dnd_until: *dnd_until,
        })
    }
}

/// Apply a `SyncDaemonPrefs` wire command to the daemon notifier.
///
/// Returns `false` for any other command, so the bridge can fall through to
/// the worker dispatch; a prefs command is consumed here and never forwarded.
/// The IPC bridge calls this once the daemon-prefs-sync slice lands, hence the
/// dead-code allowance on this branch alone.
#[allow(dead_code)]
pub(super) fn apply_wire_prefs(notifier: &mut Notifier, cmd: &crate::ipc::WireCmd) -> bool {
    match DaemonPrefs::from_wire(cmd) {
        Some(prefs) => {
            notifier.apply_prefs(prefs);
            true
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{ChatMessage, Thread};

    /// Serializes tests that share `SHARED_DND_UNTIL` (tests run in parallel),
    /// and starts each one from a clean expiry.
    fn test_guard() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let guard = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        SHARED_DND_UNTIL.store(0, Ordering::Release);
        guard
    }

    fn notifier() -> Notifier {
        Notifier {
            enabled: true,
            sound: true,
            muted: HashMap::new(),
            hidden: HashSet::new(),
            preview_hidden: HashSet::new(),
            dnd_until: 0,
            prefs_epoch: 0,
            locked_mask: false,
            seen: HashMap::new(),
            primed: true,
            baseline_ts: 0,
            baselined: true,
            since_ms: 0,
        }
    }

    fn prefs(epoch: u64, dnd_until: i64) -> DaemonPrefs {
        DaemonPrefs {
            epoch,
            enable_notifications: true,
            sound: false,
            muted_threads: HashMap::from([("muted".to_string(), i64::MAX)]),
            hidden_threads: HashSet::from(["hidden".to_string()]),
            preview_hidden_threads: HashSet::from(["preview".to_string()]),
            app_locked: false,
            hide_when_locked: false,
            dnd_until,
        }
    }

    fn incoming(text: &str) -> Thread {
        Thread {
            id: "t1".into(),
            name: "Alice".into(),
            messages: vec![ChatMessage {
                id: "m1".into(),
                sender: "Alice".into(),
                text: text.into(),
                ts: crate::login::unix_now() * 1000,
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn apply_prefs_sets_fields_and_ignores_stale_epoch() {
        let _guard = test_guard();
        let now = crate::login::unix_now();
        let mut n = notifier();
        assert!(n.apply_prefs(prefs(7, now + 3600)));
        assert!(!n.sound);
        assert!(n.preview_hidden.contains("preview"));
        assert!(n.hidden.contains("hidden"));
        assert!(n.apply_prefs(prefs(7, now + 7200)));
        assert!(!n.apply_prefs(prefs(6, 0)));
        assert_eq!(n.prefs_epoch, 7);
        assert!(n.dnd_until > now);
    }

    #[test]
    fn wire_prefs_reach_the_notifier() {
        let _guard = test_guard();
        let now = crate::login::unix_now();
        let mut n = notifier();
        let cmd = crate::ipc::WireCmd::SyncDaemonPrefs {
            epoch: 3,
            enable_notifications: false,
            sound: false,
            tray_bubble_mode: crate::gui::TrayBubbleMode::Off,
            muted_threads: HashMap::new(),
            hidden_threads: HashSet::new(),
            preview_hidden_threads: HashSet::from(["t1".to_string()]),
            privacy_blockers: crate::ipc::PrivacyBlockers::default(),
            app_locked: true,
            hide_when_locked: true,
            dnd_until: now + 60,
        };
        assert!(apply_wire_prefs(&mut n, &cmd));
        assert!(!n.enabled);
        assert!(n.preview_hidden.contains("t1"));
        assert!(n.locked_mask);
        assert!(n.dnd_until > now);
        assert!(!apply_wire_prefs(&mut n, &crate::ipc::WireCmd::EndCall));
    }

    #[test]
    fn dnd_suppresses_banners_then_expires() {
        let _guard = test_guard();
        let now = crate::login::unix_now();
        let mut n = notifier();
        n.dnd_until = now + 60;
        SHARED_DND_UNTIL.store(n.dnd_until, Ordering::Release);
        assert!(n.collect_banners(&[incoming("xin chào")], now).is_empty());

        n.dnd_until = now - 1;
        SHARED_DND_UNTIL.store(n.dnd_until, Ordering::Release);
        let mut second = incoming("tin mới");
        second.messages[0].ts += 1000;
        let banners = n.collect_banners(&[second], now);
        assert_eq!(banners.len(), 1);
        assert_eq!(n.dnd_until, 0);
    }

    #[test]
    fn preview_hidden_keeps_name_and_tag_without_text() {
        let _guard = test_guard();
        let now = crate::login::unix_now();
        let mut n = notifier();
        n.preview_hidden.insert("t1".to_string());
        let banners = n.collect_banners(&[incoming("bí mật")], now);
        assert_eq!(
            banners,
            vec![(
                "Alice".to_string(),
                super::super::PREVIEW_HIDDEN_BODY.to_string(),
                Some("t1".to_string())
            )]
        );
    }

    #[test]
    fn hidden_banner_keeps_thread_tag() {
        let _guard = test_guard();
        let now = crate::login::unix_now();
        let mut n = notifier();
        n.hidden.insert("t1".to_string());
        let banners = n.collect_banners(&[incoming("bí mật")], now);
        assert_eq!(banners.len(), 1);
        assert_eq!(banners[0].2, Some("t1".to_string()));
        assert!(!banners[0].1.contains("bí mật"));
    }

    #[test]
    fn locked_mask_hides_text_but_keeps_tag() {
        let _guard = test_guard();
        let now = crate::login::unix_now();
        let mut n = notifier();
        n.locked_mask = true;
        let banners = n.collect_banners(&[incoming("bí mật")], now);
        assert_eq!(banners[0].0, "ctdozlite");
        assert!(!banners[0].1.contains("bí mật"));
        assert_eq!(banners[0].2, Some("t1".to_string()));
    }
}
