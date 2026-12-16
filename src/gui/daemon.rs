//! Headless background mode.
//!
//! Keeps the session polling and shows desktop notifications without creating a
//! window or a GL context, so the process that runs at login stays small. It
//! holds the single-instance lock like the GUI does and serves attached GUI
//! viewers over IPC (ADR 0005): showing the GUI forwards the request to the
//! attached viewer, or spawns a new GUI process, and this daemon keeps
//! running either way — it never exits to hand over.

use super::{GuiEvent, GuiTx};
use crate::ipc::DaemonPrefs;
use crate::session::Session;
use crate::single_instance::InstanceGuard;
use eframe::egui;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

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

/// Provenance gate for a synced DND expiry against a tray-set one: a sync
/// replaces the tray expiry only when it arrived after the tray set it with
/// a newer GUI epoch, or when its expiry is later than the tray's. A stale
/// sync (expiry `0` or older and not newer) never regresses a future tray
/// DND, while an explicit later GUI preset (newer epoch) still clears it.
fn gate_synced_dnd(
    synced_dnd: u64,
    synced_at: i64,
    synced_epoch: Option<u64>,
    tray_until: i64,
    tray_set_at: i64,
    tray_epoch: Option<u64>,
    now_unix: i64,
) -> u64 {
    if tray_set_at == 0 || tray_until <= now_unix {
        return synced_dnd;
    }
    if (synced_dnd.min(i64::MAX as u64) as i64) > tray_until {
        return synced_dnd;
    }
    let epoch_newer = match (synced_epoch, tray_epoch) {
        (Some(synced), Some(tray)) => synced > tray,
        (Some(_), None) => true,
        _ => false,
    };
    if synced_at > tray_set_at && epoch_newer {
        synced_dnd
    } else {
        tray_until.max(0) as u64
    }
}

/// OS banners for one snapshot after the tray bubble mode: `Off` sends
/// none, `Simple` collapses to one generic count banner keeping the first
/// thread's click tag, `Full` sends the per-thread banners unchanged.
fn tray_bubble_banners(
    mode: super::TrayBubbleMode,
    banners: &[(String, String, Option<String>)],
) -> Vec<(String, String, Option<String>)> {
    match mode {
        super::TrayBubbleMode::Off => Vec::new(),
        super::TrayBubbleMode::Simple => banners
            .first()
            .map(|(_, _, tag)| {
                vec![(
                    "ctdozlite".to_owned(),
                    super::format_simple_tray_notification(banners.len()),
                    tag.clone(),
                )]
            })
            .unwrap_or_default(),
        super::TrayBubbleMode::Full => banners.to_vec(),
    }
}

/// Call id of the call currently ringing in this process, `0` when none.
/// Banner answer/reject actions whose id differs are dropped as stale.
static CURRENT_RINGING_CALL_ID: AtomicI64 = AtomicI64::new(0);

/// Whether `call_id` is the call currently tracked as ringing here.
fn ringing_call_matches(call_id: i64) -> bool {
    CURRENT_RINGING_CALL_ID.load(Ordering::Acquire) == call_id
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
    let initial_prefs = initial_daemon_prefs(&settings);
    initial_prefs.apply_process_state();
    let daemon_app_locked = Arc::new(AtomicBool::new(initial_prefs.app_locked));
    let shared_prefs = Arc::new(super::ipc_bridge::SharedDaemonPrefs::new(
        initial_prefs.clone(),
    ));
    let prefs_cell = shared_prefs.clone();
    let notifier = Notifier::new(initial_prefs, shared_prefs.clone());
    let show_requested = Arc::new(AtomicBool::new(false));
    let open_thread: Arc<std::sync::Mutex<Option<String>>> =
        Arc::new(std::sync::Mutex::new(None));
    let reply_thread: Arc<std::sync::Mutex<Option<String>>> =
        Arc::new(std::sync::Mutex::new(None));
    {
        let show = show_requested.clone();
        let clicked_thread = open_thread.clone();
        crate::os_notify::set_open_callback(move |tag| {
            crate::media::stop_call_sounds();
            if let Some(tag) = tag {
                *clicked_thread
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(tag);
            }
            show.store(true, Ordering::Release);
        });
        register_banner_actions(
            show_requested.clone(),
            open_thread.clone(),
            reply_thread.clone(),
        );
    }
    let mut instance_guard = instance_guard;
    // The bridge is the sole consumer of the event channel and binds IPC only
    // now that the instance lock is held, so a stale socket is a dead daemon's.
    let initial_account = initial_account_info(&session);
    let bridge = super::ipc_bridge::start(rx, notifier, initial_account, shared_prefs);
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
    super::worker::spawn_session_worker(session, gui_tx, ctx, daemon_app_locked.clone());
    if let Some(tx) = super::WORKER_TX.get() {
        let _ = tx.send(super::WorkerCmd::RefreshThreads);
    }

    let mut prefs_seen: Option<u64> = None;
    let mut intent_seq: u64 = 0;
    let mut probe_intent: Option<(Option<String>, u64)> = None;
    let mut latch_intent: Option<(Option<String>, u64)> = None;
    let mut failing: Option<((bool, Option<String>), u32)> = None;
    loop {
        if let Some((revision, prefs)) = prefs_cell.changed_since(prefs_seen) {
            prefs_seen = Some(revision);
            daemon_app_locked.store(prefs.app_locked, Ordering::Release);
        }
        let probe_show = bridge.pending_show();
        let latch_show = show_requested.load(Ordering::Acquire).then(|| {
            valid_open_thread(
                open_thread
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone(),
            )
        });
        if probe_intent.as_ref().map(|(value, _)| value) != probe_show.as_ref() {
            intent_seq += 1;
            probe_intent = probe_show.clone().map(|value| (value, intent_seq));
        }
        if latch_intent.as_ref().map(|(value, _)| value) != latch_show.as_ref() {
            intent_seq += 1;
            latch_intent = latch_show.clone().map(|value| (value, intent_seq));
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
            let reply_focus = !from_probe
                && thread.is_some()
                && reply_thread
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone()
                    == thread;
            // Forward to the viewer, else spawn a GUI; the daemon keeps
            // running and keeps the instance lock either way (D1).
            let shown = bridge.request_show(thread.as_deref(), reply_focus)
                || launch_gui(thread.clone());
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
                        let mut reply_slot = reply_thread
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        if *reply_slot == thread {
                            *reply_slot = None;
                        }
                    }
                    latch_intent = None;
                }
            } else {
                let key = (from_probe, thread);
                let attempts = match &failing {
                    Some((failed, count)) if *failed == key => count + 1,
                    _ => {
                        if prefs_cell.notifications_active() {
                            crate::os_notify::notify_background(
                                "ctdozlite",
                                "Không mở được cửa sổ. Ứng dụng vẫn chạy nền.",
                            );
                        }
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
                            let mut reply_slot = reply_thread
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            if *reply_slot == key.1 {
                                *reply_slot = None;
                            }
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
                prefs_cell.note_tray_dnd(dnd_until, now_s);
            }
            if dnd_until != 0 && !dnd_expiry_active(dnd_until, now_s) {
                dnd_until = 0;
                SHARED_DND_UNTIL.store(0, Ordering::Release);
                persist_dnd_until(0);
                prefs_cell.note_tray_dnd(0, now_s);
            }
            if let Some(tray) = tray_handle.as_mut() {
                tray.set_state(
                    bridge.unread_total(),
                    !bridge.client_attached(),
                    dnd_expiry_active(dnd_until, now_s),
                );
            }
        }
        crate::ipc::idle_wait(IDLE_WAIT);
        crate::mem_compact::trim_process_memory(false);
    }
    drop(instance_guard);
    Ok(())
}

/// Daemon prefs as loaded from settings at daemon start: only the
/// pre-attach baseline, replaced live by an attached GUI's
/// `SyncDaemonPrefs`. The preview-hidden set starts as the explicit
/// preview-hidden setting unioned with the hidden set, and `dnd_until`
/// carries the still-active settings expiry (see
/// [`crate::ipc::DaemonPrefs`] for the derivation the GUI uses live).
fn initial_daemon_prefs(settings: &super::AppSettings) -> DaemonPrefs {
    let now_unix = crate::login::unix_now();
    let disk_config = crate::app_lock::AppLockConfig::load_default();
    DaemonPrefs {
        enable_notifications: settings.enable_notifications,
        sound: settings.play_notification_sound,
        tray_bubble_mode: settings.tray_bubble_mode,
        muted_threads: settings.muted_threads.clone(),
        hidden_threads: settings.hidden_threads.iter().cloned().collect(),
        preview_hidden_threads: settings
            .hidden_threads
            .union(&settings.preview_hidden_threads)
            .cloned()
            .collect(),
        privacy_blockers: crate::ipc::PrivacyBlockers {
            typing: settings.block_typing,
            delivered: settings.block_delivered,
            seen: settings.block_seen,
        },
        app_locked: initial_app_locked_seed(&disk_config),
        hide_when_locked: initial_hide_when_locked(&disk_config),
        dnd_until: if settings.dnd_active_at(now_unix) {
            settings.dnd_until.max(0) as u64
        } else {
            0
        },
    }
}

/// Seed the daemon's live App Lock flag from the persisted config result,
/// failing closed: locked when `app_lock.json` has App Lock enabled or cannot
/// be parsed, unlocked when it is missing or explicitly disabled.
///
/// This mirrors the `external_app_locked: None` branch of the api_mcp config
/// semantics so a headless daemon (autostart/hidden launch) and a standalone
/// `--api-only` server agree on the same disk state before any GUI viewer
/// attaches. An attached viewer's `SyncDaemonPrefs` then overrides the seed
/// live. It deliberately differs from `app_lock::should_lock_on_startup`,
/// whose saved-credentials condition decides whether the GUI lock *screen*
/// shows, not whether the API surface starts closed.
fn initial_app_locked_seed(
    config_result: &anyhow::Result<Option<crate::app_lock::AppLockConfig>>,
) -> bool {
    match config_result {
        Ok(Some(cfg)) => cfg.enabled,
        Ok(None) => false,
        Err(_) => true,
    }
}

/// Whether banners must be masked while the app lock is on, per the saved
/// app-lock config (masking is the safe default when it cannot be read).
fn initial_hide_when_locked(
    config_result: &anyhow::Result<Option<crate::app_lock::AppLockConfig>>,
) -> bool {
    match config_result {
        Ok(Some(cfg)) => cfg.hide_notifications_when_locked,
        _ => true,
    }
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
        Ok(mut child) => {
            // The GUI may exit long before the daemon: reap it on a detached
            // thread so it never lingers as a zombie under the daemon.
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            true
        }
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
    reply_thread: Arc<std::sync::Mutex<Option<String>>>,
) {
    crate::os_notify::set_banner_action_callback(move |action| {
        use crate::os_notify::BannerAction;
        let call_command = banner_call_command(&action);
        let action_call_id = match &action {
            BannerAction::AnswerCall { call_id, .. }
            | BannerAction::RejectCall { call_id, .. } => Some(*call_id),
            BannerAction::Reply { .. } => None,
        };
        match action {
            BannerAction::Reply { thread_id } => {
                *reply_thread
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(thread_id.clone());
                *open_thread
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(thread_id);
                show_requested.store(true, Ordering::Release);
            }
            BannerAction::AnswerCall { .. } | BannerAction::RejectCall { .. } => {
                if action_call_id.is_some_and(ringing_call_matches) {
                    crate::media::stop_call_sounds();
                    if let (Some(tx), Some(command)) =
                        (super::WORKER_TX.get(), call_command)
                    {
                        let _ = tx.send(command);
                    }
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
        BannerAction::AnswerCall { call_id, .. } => Some(super::WorkerCmd::AnswerCall {
            accept: true,
            cam_start_off: true,
            call_id: call_id.to_string(),
        }),
        BannerAction::RejectCall { call_id, .. } => Some(super::WorkerCmd::AnswerCall {
            accept: false,
            cam_start_off: false,
            call_id: call_id.to_string(),
        }),
        BannerAction::Reply { .. } => None,
    }
}

/// Call sounds are daemon-owned in IPC mode (ADR 0005, D7 as amended):
/// the notifier feeds every call event to a
/// [`crate::media::CallSoundTracker`] and applies the decision to the
/// shared synthesized-tone player, whether or not a viewer is attached.

/// Turns worker events into desktop notifications. Owned by the IPC bridge
/// consumer thread, which calls `handle` per event before caching/forwarding.
///
/// Its user-facing prefs come from [`crate::ipc::DaemonPrefs`]: the attached
/// GUI replaces them live over `SyncDaemonPrefs` and the running notifier
/// folds each accepted snapshot in, so no restart or startup re-snapshot is
/// needed.
pub(super) struct Notifier {
    /// Current daemon-owner prefs (settings baseline until the first sync).
    prefs: DaemonPrefs,
    /// Live prefs cell shared with the IPC bridge reader threads.
    shared_prefs: Arc<super::ipc_bridge::SharedDaemonPrefs>,
    /// Revision of the shared cell last folded into `prefs`.
    prefs_revision_seen: Option<u64>,
    /// Last message timestamp seen per thread, to notify once per new message.
    ///
    /// A timestamp, not a message id: the same message can appear under a local
    /// id in one snapshot and its server id in the next, which would notify
    /// again every time.
    seen: HashMap<String, i64>,
    /// Whether the first snapshot has been recorded. Startup unread history is
    /// not news, so it only fills `seen` and `baseline_ts`.
    primed: bool,
    /// Call-sound decision state for the in-flight call (if any).
    call_sounds: crate::media::CallSoundTracker,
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

/// Fold live mute/unmute control events into the daemon's notification
/// prefs, so banners respect a mute set from another device at once (the
/// attached GUI's `SyncDaemonPrefs` would otherwise lag until its next sync).
///
/// Mirrors the GUI's `apply_mute_events_to_state` settings half: the event's
/// `settings_until` (falling back to the wire expiry, then indefinite) is the
/// value stored in `muted_threads`.
fn fold_mute_events(
    muted_threads: &mut HashMap<String, i64>,
    events: &[crate::chat::MuteControlEvent],
) -> bool {
    let mut changed = false;
    for ev in events {
        if ev.muted {
            let until_val = ev
                .settings_until
                .unwrap_or_else(|| ev.muted_until.unwrap_or(-1));
            crate::unread::set_muted_thread(muted_threads, &ev.thread_id, ev.is_group, until_val);
        } else {
            crate::unread::clear_muted_thread(muted_threads, &ev.thread_id, ev.is_group);
        }
        changed = true;
    }
    changed
}

impl Notifier {
    /// Build the notifier from the daemon's settings baseline.
    fn new(prefs: DaemonPrefs, shared_prefs: Arc<super::ipc_bridge::SharedDaemonPrefs>) -> Self {
        Self {
            prefs,
            shared_prefs,
            prefs_revision_seen: None,
            seen: HashMap::new(),
            primed: false,
            call_sounds: crate::media::CallSoundTracker::new(),
            baseline_ts: 0,
            baselined: false,
            since_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0),
        }
    }

    /// Replace every user-facing preference from the latest GUI sync.
    ///
    /// Called by the consumer whenever the shared cell's revision advances,
    /// so a settings toggle in the viewer takes effect on the running daemon
    /// with no restart. Also re-applies the process-local privacy statics
    /// (the daemon worker's outbound typing/delivered/seen paths consult
    /// them) and stops an active ring when alerts are turned off. Publishes
    /// the DND expiry to [`SHARED_DND_UNTIL`] so the tray and the ring check
    /// see the synced value at once.
    ///
    /// Tray-set DND provenance wins over a stale sync: the synced expiry is
    /// folded through [`gate_synced_dnd`] against the tray record in the
    /// shared cell, so a future tray expiry is never regressed by an older
    /// GUI snapshot, while a newer explicit GUI preset still clears it.
    pub(super) fn apply_prefs(&mut self, prefs: &DaemonPrefs) {
        let (tray_until, tray_set_at, tray_epoch, _) = self.shared_prefs.tray_provenance();
        let (sync_epoch, synced_at) = self.shared_prefs.sync_provenance();
        let mut accepted = prefs.clone();
        accepted.dnd_until = gate_synced_dnd(
            prefs.dnd_until,
            synced_at,
            sync_epoch,
            tray_until,
            tray_set_at,
            tray_epoch,
            crate::login::unix_now(),
        );
        self.prefs = accepted.clone();
        accepted.apply_process_state();
        SHARED_DND_UNTIL.store(
            accepted.dnd_until.min(i64::MAX as u64) as i64,
            Ordering::Release,
        );
        if !accepted.notifications_active() || !accepted.sound {
            self.call_sounds.silence_loops();
            crate::media::stop_call_sounds();
        }
    }

    /// Fold any newer shared prefs in (cheap when current: one locked
    /// revision check, no cloning).
    fn refresh_shared_prefs(&mut self) {
        if let Some((revision, prefs)) = self.shared_prefs.changed_since(self.prefs_revision_seen)
        {
            self.prefs_revision_seen = Some(revision);
            self.apply_prefs(&prefs);
        }
    }

    /// Whether DND is active at `now_unix`. The shared expiry wins, so a tray
    /// toggle or synced pref applies immediately; an expired value clears
    /// itself instead of suppressing forever.
    fn dnd_active_at(&mut self, now_unix: i64) -> bool {
        let shared = SHARED_DND_UNTIL.load(Ordering::Acquire);
        let local = self.prefs.dnd_until.min(i64::MAX as u64) as i64;
        let mut dnd_until = if shared != local { shared } else { local };
        if dnd_until != 0 && !dnd_expiry_active(dnd_until, now_unix) {
            dnd_until = 0;
            SHARED_DND_UNTIL.store(0, Ordering::Release);
        }
        self.prefs.dnd_until = dnd_until.max(0) as u64;
        dnd_expiry_active(dnd_until, now_unix)
    }

    /// Dispatch one worker event to the daemon-side notification state.
    ///
    /// `ReactionEventsReceived` is deliberately not handled: its payload
    /// (message/client ids, sender id, emoji, timestamp) carries no message
    /// text and no reactor display name, and the daemon's cached threads hold
    /// no message bodies to look them up, so a faithful reaction banner
    /// cannot be built here. Counts still reach attached viewers through the
    /// bridge forward and the viewer's own reaction handler; a daemon-side
    /// reaction banner stays a documented residual.
    pub(super) fn handle(&mut self, event: &GuiEvent) {
        self.refresh_shared_prefs();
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
                is_group,
                ..
            } => {
                CURRENT_RINGING_CALL_ID.store(*call_id, Ordering::Release);
                let now_unix = crate::login::unix_now();
                let caller_muted = crate::unread::active_mute_until(
                    &self.prefs.muted_threads,
                    caller_id,
                    *is_group,
                    now_unix,
                )
                .is_some();
                let dnd_active = self.dnd_active_at(now_unix);
                let sound_action = self.call_sounds.on_event(
                    crate::media::CallSoundTrigger::IncomingCall,
                    self.prefs.sound && self.prefs.enable_notifications,
                    dnd_active,
                    caller_muted,
                );
                crate::media::apply_call_sound_action(sound_action);
                if !caller_muted
                    && self.prefs.enable_notifications
                    && !self.dnd_active_at(now_unix)
                {
                    let is_video = *is_video;
                    let kind = if is_video { "gọi video" } else { "gọi thoại" };
                    let caller_hidden = self.prefs.hidden_threads.contains(caller_id);
                    if self.prefs.masked_when_locked() || caller_hidden {
                        crate::os_notify::notify_background(
                            "Cuộc gọi đến",
                            &format!("Mở ctdozlite để trả lời cuộc {kind}."),
                        );
                    } else {
                        crate::os_notify::notify_call_tagged(
                            &format!("Cuộc {kind} đến từ {caller_name}"),
                            &format!("Mở ctdozlite để trả lời cuộc {kind}."),
                            *call_id,
                            caller_id,
                        );
                    }
                }
            }
            GuiEvent::SessionExpired(_) => {
                if self.prefs.notifications_active() {
                    crate::os_notify::notify_background(
                        "ctdozlite",
                        "Phiên đăng nhập đã hết hạn. Mở ctdozlite để đăng nhập lại.",
                    );
                }
            }
            GuiEvent::CallRejected { .. } => {
                CURRENT_RINGING_CALL_ID.store(0, Ordering::Release);
                let now_unix = crate::login::unix_now();
                let dnd_active = self.dnd_active_at(now_unix);
                let sound_action = self.call_sounds.on_event(
                    crate::media::CallSoundTrigger::Rejected,
                    self.prefs.sound && self.prefs.enable_notifications,
                    dnd_active,
                    false,
                );
                crate::media::apply_call_sound_action(sound_action);
            }
            GuiEvent::CallStateChanged(state) => {
                CURRENT_RINGING_CALL_ID.store(0, Ordering::Release);
                if let Some(trigger) = crate::media::call_sound_trigger_for_state(state) {
                    let now_unix = crate::login::unix_now();
                    let dnd_active = self.dnd_active_at(now_unix);
                    let sound_action = self.call_sounds.on_event(
                        trigger,
                        self.prefs.sound && self.prefs.enable_notifications,
                        dnd_active,
                        false,
                    );
                    crate::media::apply_call_sound_action(sound_action);
                }
            }
            GuiEvent::ReminderDue(items) if self.prefs.enable_notifications && !items.is_empty() => {
                let first = &items[0];
                let now = crate::login::unix_now() as i64;
                let muted = crate::unread::active_mute_until(
                    &self.prefs.muted_threads,
                    &first.thread_id,
                    true,
                    now,
                )
                .is_some()
                    || crate::unread::active_mute_until(
                        &self.prefs.muted_threads,
                        &first.thread_id,
                        false,
                        now,
                    )
                    .is_some();
                if self.prefs.sound && !muted {
                    crate::media::play_notification_chime();
                }
                let extra = if items.len() > 1 {
                    format!(" (+{} nhắc khác)", items.len() - 1)
                } else {
                    String::new()
                };
                let body = if self.prefs.hidden_threads.contains(&first.thread_id) {
                    format!("Bạn có nhắc hẹn đến hạn{extra}")
                } else {
                    let preview: String = first.text_preview.chars().take(80).collect();
                    format!("{preview}{extra}")
                };
                crate::os_notify::notify_background("⏰ Bạn có nhắc hẹn đến hạn", &body);
            }
            GuiEvent::MuteEventsReceived { events, .. } => {
                fold_mute_events(&mut self.prefs.muted_threads, events);
            }
            _ => {}
        }
    }

    /// Banner `(title, body, click tag)` for one new message, honoring the
    /// lock mask, hidden (name and content) and preview-hidden (content
    /// only) sets.
    fn banner_for(
        &self,
        thread: &crate::chat::Thread,
        text: &str,
    ) -> (String, String, Option<String>) {
        if self.prefs.masked_when_locked() {
            let (title, body) =
                crate::app_lock::mask_notification_content(true, true, "", "", 0);
            return (title, body, Some(thread.id.clone()));
        }
        if self.prefs.hidden_threads.contains(&thread.id) {
            return (
                "ctdozlite".to_owned(),
                "Bạn có thông báo mới".to_owned(),
                Some(thread.id.clone()),
            );
        }
        if self.prefs.preview_hidden_threads.contains(&thread.id) {
            return super::chat_banner_payload(&thread.name, text, &thread.id, false, true);
        }
        let body = if text.trim().is_empty() {
            "Tin nhắn mới".to_owned()
        } else {
            crate::os_notify::compact_text(text, 120)
        };
        (thread.name.clone(), body, Some(thread.id.clone()))
    }

    fn on_snapshot(&mut self, threads: &[crate::chat::Thread]) {
        let banners = self.collect_banners(threads, crate::login::unix_now());
        if self.prefs.notifications_active() && !banners.is_empty() {
            if self.prefs.sound {
                crate::media::play_notification_chime();
            }
            let banners = tray_bubble_banners(self.prefs.tray_bubble_mode, &banners);
            if !banners.is_empty() {
                crate::os_notify::notify_chat_batch_tagged(&banners);
            }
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
            let previous = self.seen.get(&thread.id).copied();
            let floor = previous.unwrap_or(self.baseline_ts);
            self.seen.insert(thread.id.clone(), floor.max(last_ts));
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
            if crate::unread::is_thread_muted(&self.prefs.muted_threads, thread, now) {
                continue;
            }
            banners.push(self.banner_for(thread, &last.text));
        }
        if self.baselined {
            self.primed = true;
        }
        banners
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::PrivacyBlockers;
    use std::collections::BTreeSet;

    /// Serializes tests that share `SHARED_DND_UNTIL` (tests run in parallel),
    /// and starts each one from a clean expiry.
    fn test_guard() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let guard = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        SHARED_DND_UNTIL.store(0, Ordering::Release);
        guard
    }

    fn prefs() -> DaemonPrefs {
        DaemonPrefs {
            enable_notifications: true,
            sound: true,
            tray_bubble_mode: super::super::TrayBubbleMode::Full,
            muted_threads: HashMap::new(),
            hidden_threads: BTreeSet::new(),
            preview_hidden_threads: BTreeSet::new(),
            privacy_blockers: PrivacyBlockers::default(),
            app_locked: false,
            hide_when_locked: false,
            dnd_until: 0,
        }
    }

    fn notifier(prefs: DaemonPrefs) -> Notifier {
        let shared = Arc::new(super::super::ipc_bridge::SharedDaemonPrefs::new(
            prefs.clone(),
        ));
        Notifier::new(prefs, shared)
    }

    fn thread(id: &str) -> crate::chat::Thread {
        crate::chat::Thread {
            id: id.to_string(),
            name: "An".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn mute_events_fold_into_daemon_prefs() {
        let mut muted: HashMap<String, i64> = HashMap::new();
        let events = [
            crate::chat::MuteControlEvent {
                thread_id: "g1".to_string(),
                is_group: true,
                muted: true,
                muted_until: Some(100),
                settings_until: Some(-1),
            },
            crate::chat::MuteControlEvent {
                thread_id: "u2".to_string(),
                is_group: false,
                muted: true,
                muted_until: None,
                settings_until: None,
            },
        ];
        assert!(fold_mute_events(&mut muted, &events));
        assert_eq!(muted.get("g1"), Some(&-1), "settings_until wins for the settings map");
        assert_eq!(
            muted.get("2"),
            Some(&-1),
            "DM keys normalize to the bare peer id; no expiry means indefinite"
        );
        fold_mute_events(
            &mut muted,
            &[crate::chat::MuteControlEvent {
                thread_id: "g1".to_string(),
                is_group: true,
                muted: false,
                ..Default::default()
            }],
        );
        assert!(!muted.contains_key("g1"), "unmute clears the entry");
        assert_eq!(muted.get("2"), Some(&-1), "unrelated threads stay muted");
    }

    fn incoming(text: &str) -> crate::chat::Thread {
        crate::chat::Thread {
            id: "t1".into(),
            name: "Alice".into(),
            messages: vec![crate::chat::ChatMessage {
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
    fn banner_hides_content_per_hidden_sets() {
        let n = notifier(prefs());
        let t = thread("t1");
        assert_eq!(
            n.banner_for(&t, "xin chào"),
            ("An".to_string(), "xin chào".to_string(), Some("t1".to_string()))
        );
        assert_eq!(
            n.banner_for(&t, ""),
            ("An".to_string(), "Tin nhắn mới".to_string(), Some("t1".to_string()))
        );

        let mut p = prefs();
        p.preview_hidden_threads.insert("t1".to_string());
        let n = notifier(p);
        assert_eq!(
            n.banner_for(&t, "xin chào"),
            (
                "An".to_string(),
                super::super::PREVIEW_HIDDEN_BODY.to_string(),
                Some("t1".to_string())
            ),
            "preview-hidden keeps the name but drops the text"
        );

        let mut p = prefs();
        p.hidden_threads.insert("t1".to_string());
        p.preview_hidden_threads.insert("t1".to_string());
        let n = notifier(p);
        assert_eq!(
            n.banner_for(&t, "xin chào"),
            ("ctdozlite".to_string(), "Bạn có thông báo mới".to_string(), Some("t1".to_string())),
            "hidden wins over preview-hidden and keeps the click tag"
        );
    }

    #[test]
    fn banner_masks_everything_while_locked() {
        let mut p = prefs();
        p.app_locked = true;
        p.hide_when_locked = false;
        let n = notifier(p);
        assert_eq!(n.banner_for(&thread("t1"), "xin chào").1, "xin chào");

        let mut p = prefs();
        p.app_locked = true;
        p.hide_when_locked = true;
        let n = notifier(p);
        let (title, body, tag) = n.banner_for(&thread("t1"), "xin chào");
        assert_eq!(title, "ctdozlite");
        assert!(!body.contains("xin chào"));
        assert_eq!(tag, Some("t1".to_string()), "the click tag survives masking");
    }

    #[test]
    fn apply_prefs_updates_the_running_notifier() {
        let mut n = notifier(prefs());
        let mut p = prefs();
        p.enable_notifications = false;
        p.dnd_until = (crate::login::unix_now() as u64) + 600;
        n.apply_prefs(&p);
        assert!(!n.prefs.notifications_active(), "DND turns alerts off");
        assert!(n.prefs.dnd_active());
        assert_eq!(SHARED_DND_UNTIL.load(Ordering::Acquire), p.dnd_until as i64);
    }

    #[test]
    fn dnd_suppresses_banners_then_expires() {
        let _guard = test_guard();
        let now = crate::login::unix_now();
        let mut n = notifier(prefs());
        n.primed = true;
        n.baselined = true;
        n.prefs.dnd_until = (now + 60) as u64;
        SHARED_DND_UNTIL.store(now + 60, Ordering::Release);
        assert!(n.collect_banners(&[incoming("xin chào")], now).is_empty());

        SHARED_DND_UNTIL.store(now - 1, Ordering::Release);
        let mut second = incoming("tin mới");
        second.messages[0].ts += 1000;
        let banners = n.collect_banners(&[second], now);
        assert_eq!(banners.len(), 1);
        assert_eq!(SHARED_DND_UNTIL.load(Ordering::Acquire), 0);
    }

    #[test]
    fn shared_prefs_sync_reaches_the_notifier() {
        let _guard = test_guard();
        let now = crate::login::unix_now();
        let mut p = prefs();
        p.preview_hidden_threads.insert("t1".to_string());
        p.app_locked = true;
        p.hide_when_locked = true;
        p.dnd_until = (now + 60) as u64;
        let shared = Arc::new(super::super::ipc_bridge::SharedDaemonPrefs::new(prefs()));
        let mut n = Notifier::new(prefs(), shared.clone());
        assert!(shared.offer(3, p));
        n.refresh_shared_prefs();
        let (title, body, tag) = n.banner_for(&incoming("bí mật"), "bí mật");
        assert_eq!(title, "ctdozlite");
        assert!(!body.contains("bí mật"));
        assert_eq!(tag, Some("t1".to_string()));
        assert!(n.dnd_active_at(now));
    }

    #[test]
    fn initial_prefs_union_preview_and_carry_active_dnd() {
        let mut settings = super::super::AppSettings::default();
        settings
            .preview_hidden_threads
            .insert("explicit-only".to_string());
        settings.hidden_threads.insert("hidden-locked".to_string());
        settings.dnd_until = crate::login::unix_now() + 3600;
        let prefs = initial_daemon_prefs(&settings);
        assert!(prefs.preview_hidden_threads.contains("explicit-only"));
        assert!(prefs.preview_hidden_threads.contains("hidden-locked"));
        assert_eq!(prefs.dnd_until, settings.dnd_until as u64);
        settings.dnd_until = 1;
        assert_eq!(initial_daemon_prefs(&settings).dnd_until, 0);
    }

    #[test]
    fn initial_app_locked_seed_matches_disk_semantics() {
        use crate::app_lock::AppLockConfig;
        let enabled = AppLockConfig {
            enabled: true,
            ..AppLockConfig::default()
        };
        assert!(
            initial_app_locked_seed(&Ok(Some(enabled))),
            "enabled persisted config seeds locked (fail-closed before any viewer attaches)"
        );
        assert!(
            !initial_app_locked_seed(&Ok(Some(AppLockConfig::default()))),
            "disabled persisted config seeds unlocked"
        );
        assert!(
            !initial_app_locked_seed(&Ok(None)),
            "missing persisted config seeds unlocked"
        );
        assert!(
            initial_app_locked_seed(&Err(anyhow::anyhow!("corrupt config"))),
            "unreadable persisted config seeds locked (fail-closed)"
        );
    }

    #[test]
    fn tray_gate_keeps_future_tray_dnd_against_stale_syncs() {
        assert_eq!(
            gate_synced_dnd(0, 100, Some(1), 1000, 200, Some(5), 300),
            1000,
            "a sync older than the tray set never regresses it"
        );
        assert_eq!(
            gate_synced_dnd(0, 300, Some(6), 1000, 200, Some(5), 300),
            0,
            "a newer explicit GUI preset still clears"
        );
        assert_eq!(
            gate_synced_dnd(2000, 100, Some(1), 1000, 200, Some(5), 300),
            2000,
            "a later synced expiry wins outright"
        );
        assert_eq!(gate_synced_dnd(0, 300, Some(6), 1000, 0, None, 300), 0);
    }

    #[test]
    fn tray_provenance_blocks_stale_then_allows_explicit_off() {
        let _guard = test_guard();
        let now = crate::login::unix_now();
        let tray_until = now + 3600;
        let shared = Arc::new(super::super::ipc_bridge::SharedDaemonPrefs::new(prefs()));
        let mut n = Notifier::new(prefs(), shared.clone());
        shared.note_tray_dnd(tray_until, now - 10);
        assert!(shared.offer_at(1, prefs(), now - 20));
        n.refresh_shared_prefs();
        assert_eq!(n.prefs.dnd_until, tray_until as u64);
        assert!(shared.offer_at(2, prefs(), now));
        n.refresh_shared_prefs();
        assert_eq!(n.prefs.dnd_until, 0);
    }

    #[test]
    fn tray_bubble_modes_shape_daemon_banners() {
        let banners = vec![
            ("An".to_string(), "hi".to_string(), Some("t1".to_string())),
            ("Bình".to_string(), "yo".to_string(), Some("t2".to_string())),
        ];
        assert!(
            tray_bubble_banners(super::super::TrayBubbleMode::Off, &banners).is_empty(),
            "Off sends no OS banner"
        );
        assert_eq!(
            tray_bubble_banners(super::super::TrayBubbleMode::Simple, &banners),
            vec![(
                "ctdozlite".to_string(),
                "Có 2 tin nhắn mới".to_string(),
                Some("t1".to_string())
            )]
        );
        assert_eq!(
            tray_bubble_banners(super::super::TrayBubbleMode::Full, &banners),
            banners
        );
    }

    #[test]
    fn ringing_call_match_uses_tracked_call_id() {
        CURRENT_RINGING_CALL_ID.store(7, Ordering::Release);
        assert!(ringing_call_matches(7));
        assert!(!ringing_call_matches(8));
        CURRENT_RINGING_CALL_ID.store(0, Ordering::Release);
    }

    #[test]
    fn banner_call_actions_map_to_daemon_worker_commands() {
        use crate::os_notify::BannerAction;
        match banner_call_command(&BannerAction::AnswerCall {
            call_id: 7,
            caller_id: "42".to_owned(),
        }) {
            Some(crate::gui::WorkerCmd::AnswerCall {
                accept: true,
                cam_start_off: true,
                call_id,
            }) if call_id == "7" => {}
            _ => panic!("answer must map to AnswerCall{{accept:true, cam_start_off:true}}"),
        }
        match banner_call_command(&BannerAction::RejectCall {
            call_id: 7,
            caller_id: "42".to_owned(),
        }) {
            Some(crate::gui::WorkerCmd::AnswerCall {
                accept: false,
                cam_start_off: false,
                ..
            }) => {}
            _ => panic!("reject must map to AnswerCall{{accept:false, cam_start_off:false}}"),
        }
        assert!(banner_call_command(&BannerAction::Reply {
            thread_id: "42".to_owned()
        })
        .is_none());
    }
}
