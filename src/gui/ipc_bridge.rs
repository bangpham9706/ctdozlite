//! Daemon-side IPC bridge (ADR 0005, D6): the daemon is the permanent owner
//! and the GUI is a viewer that attaches over `crate::ipc`.
//!
//! One consumer thread owns the daemon's `GuiEvent` receiver: per event it
//! runs the [`Notifier`], refreshes the snapshot cache, republishes the
//! worker's thread watch-lists (`KNOWN_THREADS` / `VANISH_THREADS`) from that
//! cache, converts the event to a `WireEvent` and enqueues it for the
//! attached client. A per-client writer thread drains a bounded queue
//! (256 frames / 32 MiB, superseded `Threads` frames coalesced); overflow
//! disconnects the slow client instead of blocking the bridge. The accept
//! loop and one reader thread per connection implement the ADR handshake:
//! first frame `Hello` within 5 s, probes never attach, a second snapshot
//! request while attached gets forwarded show/open + `Error{Busy}`.

use super::daemon::Notifier;
use super::GuiEvent;
use crate::chat::Thread;
use crate::ipc::{
    self, AccountInfo, ClientMsg, DaemonPrefs, Envelope, ServerMsg, WireEvent, ERR_BUSY,
    ERR_UNKNOWN_MESSAGE, ERR_UNSUPPORTED_PROTOCOL, PROTOCOL_V,
};
use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Live-event queue bound: at most this many frames waiting for the writer.
const MAX_QUEUED_FRAMES: usize = 256;
/// Live-event queue bound: at most this many serialized bytes queued.
const MAX_QUEUED_BYTES: usize = 32 * 1024 * 1024;
/// The first frame on a connection must arrive within this window.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// Inbound-idle watchdog: a viewer silent in both directions for this long
/// is considered gone (three missed 20 s client pings) and its connection is
/// shut down, freeing the single-client slot.
const INBOUND_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// How often the watchdog samples the activity timestamp.
const WATCHDOG_TICK: Duration = Duration::from_secs(5);
/// Soft per-frame budget when a thread-list event is chunked at enqueue:
/// a single `Threads`/`HistoryThreadsLoaded` frame must never approach the
/// 32 MiB wire cap, so lists split into same-kind frames under this size.
const MAX_THREAD_CHUNK_BYTES: usize = 8 * 1024 * 1024;

/// Whether a GUI viewer currently has the snapshot attached. The daemon's
/// call ringtone checks this: while attached, the viewer rings in-app and
/// the daemon only sends the OS call banner (ADR 0005, D7).
static GUI_ATTACHED: AtomicBool = AtomicBool::new(false);

/// Next attach generation; lets a stale reader/writer avoid detaching a
/// newer client that replaced it.
static NEXT_CLIENT_ID: AtomicU64 = AtomicU64::new(1);

/// `true` while a GUI viewer is attached to the daemon.
pub(crate) fn gui_attached() -> bool {
    GUI_ATTACHED.load(Ordering::Acquire)
}

/// Whether `id` names a real conversation (empty and `"0"` never do).
fn valid_thread_id(id: &str) -> bool {
    !id.is_empty() && id != "0"
}

/// Lock a mutex, recovering the inner value if a panicking thread poisoned it
/// (the same policy the rest of the GUI uses for its statics).
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Liveness timestamp shared by one attached connection's reader, writer and
/// idle watchdog.
struct ClientActivity {
    last: Mutex<Instant>,
    stop: AtomicBool,
}

impl ClientActivity {
    fn new() -> Self {
        Self {
            last: Mutex::new(Instant::now()),
            stop: AtomicBool::new(false),
        }
    }

    fn touch(&self) {
        *lock(&self.last) = Instant::now();
    }

    fn request_stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    fn stale(&self) -> bool {
        lock(&self.last).elapsed() >= INBOUND_IDLE_TIMEOUT
    }
}

/// Daemon handle kept by `daemon::run`: thread-safe queries plus show routing.
pub(crate) struct BridgeHandle {
    shared: Arc<BridgeShared>,
    /// Whether the IPC listener bound at `start` (always `true` where IPC
    /// does not exist yet and the legacy show socket is the only channel).
    listener_bound: bool,
}

impl BridgeHandle {
    /// `true` while a GUI viewer holds the snapshot (tray: window is up).
    pub(crate) fn client_attached(&self) -> bool {
        gui_attached()
    }

    /// Total unread messages across the cached threads, for the tray dot.
    pub(crate) fn unread_total(&self) -> usize {
        lock(&self.shared.cache).unread_total
    }

    /// `false` once the worker event channel has closed (worker died).
    pub(crate) fn consumer_alive(&self) -> bool {
        self.shared.consumer_alive.load(Ordering::Acquire)
    }

    /// Forward a show request to the attached client: `OpenThread` when a
    /// conversation is named, plain `ShowWindow` otherwise. `reply_focus`
    /// marks a banner Reply origin so the GUI focuses its composer. Returns
    /// `false` when nobody is attached (the caller then spawns a GUI).
    pub(crate) fn request_show(&self, open_thread: Option<&str>, reply_focus: bool) -> bool {
        forward_show(
            &self.shared,
            open_thread.map(str::to_string),
            reply_focus,
        )
    }

    /// Whether the IPC listener bound at startup. The daemon loop registers
    /// the legacy show-socket listener only then: without IPC, a GUI spawned
    /// from that latch falls back to `notify_running` and would re-latch a
    /// show request about once a second forever.
    pub(crate) fn listener_bound(&self) -> bool {
        self.listener_bound
    }

    /// The oldest show requested by a probe (`Hello.want_show`), peeked
    /// without taking it: the daemon loop clears it only once the show
    /// succeeded, then peeks the next queued intent. Outer `None` = no
    /// pending probe show; inner is the thread to open, if any.
    pub(crate) fn pending_show(&self) -> Option<Option<String>> {
        lock(&self.shared.pending_show).front().cloned()
    }

    /// Pop the front pending probe show only if it is still `expected`
    /// (per-item compare-and-clear: intents queued behind it survive).
    pub(crate) fn clear_pending_show(&self, expected: &Option<Option<String>>) {
        let mut queue = lock(&self.shared.pending_show);
        if queue.front() == expected.as_ref() {
            queue.pop_front();
        }
    }
}

/// Live daemon-prefs cell shared by the attach reader threads (writers, via
/// `SyncDaemonPrefs`), the bridge consumer's notifier (reader, via
/// [`SharedDaemonPrefs::changed_since`]) and attach handling (epoch reset).
///
/// Epoch guard: the first sync after an attach always applies because
/// `last_epoch` resets to `None` on attach (even epoch `0` is accepted); after
/// that only a strictly greater epoch applies, an equal epoch is an
/// idempotent no-op, and a smaller epoch is dropped as stale. A monotonic
/// `revision` lets the notifier notice accepted changes even when a new
/// viewer's epochs restart.
pub(crate) struct SharedDaemonPrefs {
    state: Mutex<DaemonPrefsState>,
}

struct DaemonPrefsState {
    last_epoch: Option<u64>,
    revision: u64,
    applied: Option<DaemonPrefs>,
    /// DND expiry last set by the daemon tray toggle, `0` when unset.
    tray_dnd_until: i64,
    /// Unix seconds when the tray set `tray_dnd_until`.
    tray_set_at: i64,
    /// GUI epoch in force when the tray last toggled (`None` before any sync
    /// or after an attach reset, where epochs restart).
    tray_epoch: Option<u64>,
    /// Bumps on every tray toggle so provenance is monotonic within a run.
    tray_seq: u64,
    /// Unix seconds when the last accepted sync arrived in this process.
    synced_at: i64,
}

impl SharedDaemonPrefs {
    /// Start from the daemon's settings baseline (revision 1, no epoch yet).
    pub(crate) fn new(initial: DaemonPrefs) -> Self {
        Self {
            state: Mutex::new(DaemonPrefsState {
                last_epoch: None,
                revision: 1,
                applied: Some(initial),
                tray_dnd_until: 0,
                tray_set_at: 0,
                tray_epoch: None,
                tray_seq: 0,
                synced_at: 0,
            }),
        }
    }

    /// Offer a synced snapshot at the current wall time.
    pub(crate) fn offer(&self, epoch: u64, prefs: DaemonPrefs) -> bool {
        self.offer_at(epoch, prefs, crate::login::unix_now())
    }

    /// Offer a synced snapshot stamped `at_unix` (the arrival time the tray
    /// provenance gate compares against). Returns `true` when accepted
    /// (stored, or an exact repeat of the current epoch); a stale epoch
    /// returns `false` and changes nothing. A stored snapshot applies its
    /// process-level effects (the privacy statics) in this daemon process at
    /// once, before the consumer thread next folds it into the notifier.
    pub(crate) fn offer_at(&self, epoch: u64, prefs: DaemonPrefs, at_unix: i64) -> bool {
        let stored = {
            let mut state = lock(&self.state);
            match state.last_epoch {
                Some(last) if epoch < last => return false,
                Some(last) if epoch == last => false,
                _ => {
                    state.last_epoch = Some(epoch);
                    state.revision = state.revision.saturating_add(1);
                    state.applied = Some(prefs.clone());
                    state.synced_at = at_unix;
                    true
                }
            }
        };
        if stored {
            prefs.apply_process_state();
            if !prefs.notifications_active() || !prefs.sound {
                super::daemon::stop_ringing();
            }
        }
        true
    }

    /// Record a tray-set DND expiry (`until`, unix seconds) with its set
    /// time and the GUI epoch in force right now, bumping the tray sequence.
    pub(crate) fn note_tray_dnd(&self, until: i64, set_at: i64) {
        let mut state = lock(&self.state);
        state.tray_dnd_until = until;
        state.tray_set_at = set_at;
        state.tray_epoch = state.last_epoch;
        state.tray_seq = state.tray_seq.saturating_add(1);
    }

    /// Tray DND provenance: `(expiry, set_at_unix, gui_epoch_at_set, seq)`.
    pub(crate) fn tray_provenance(&self) -> (i64, i64, Option<u64>, u64) {
        let state = lock(&self.state);
        (
            state.tray_dnd_until,
            state.tray_set_at,
            state.tray_epoch,
            state.tray_seq,
        )
    }

    /// Last accepted sync provenance: `(gui_epoch, arrival_unix_seconds)`.
    pub(crate) fn sync_provenance(&self) -> (Option<u64>, i64) {
        let state = lock(&self.state);
        (state.last_epoch, state.synced_at)
    }

    /// Whether the currently applied prefs allow notifications right now.
    pub(crate) fn notifications_active(&self) -> bool {
        let state = lock(&self.state);
        state
            .applied
            .as_ref()
            .is_some_and(|prefs| prefs.notifications_active())
    }

    /// The applied prefs when their revision differs from `seen_revision`.
    pub(crate) fn changed_since(&self, seen_revision: Option<u64>) -> Option<(u64, DaemonPrefs)> {
        let state = lock(&self.state);
        if seen_revision == Some(state.revision) {
            None
        } else {
            state
                .applied
                .as_ref()
                .map(|prefs| (state.revision, prefs.clone()))
        }
    }

    /// Forget the epoch floor on a new attach: the next sync always applies.
    /// The last applied prefs stay in force until it lands. The tray epoch
    /// is forgotten too, since a fresh viewer's epochs restart.
    pub(crate) fn reset_epoch(&self) {
        let mut state = lock(&self.state);
        state.last_epoch = None;
        state.tray_epoch = None;
    }

    /// Whether an incoming call may ring right now (notifications and sound
    /// enabled, no do-not-disturb).
    pub(crate) fn ring_enabled(&self) -> bool {
        let state = lock(&self.state);
        state.applied.as_ref().is_some_and(|prefs| {
            prefs.sound && prefs.notifications_active()
        })
    }
}

/// Start the bridge: consumer thread over `rx`, plus (Unix) the accept loop
/// bound after the caller already holds the instance lock. Binding failure is
/// logged and the bridge keeps running without a listener (fail-open, like
/// the legacy show socket); the handle reports it via `listener_bound` so
/// the caller can gate the legacy show listener on it.
pub(crate) fn start(
    rx: mpsc::Receiver<GuiEvent>,
    notifier: Notifier,
    initial_account: Option<AccountInfo>,
    shared_prefs: Arc<SharedDaemonPrefs>,
) -> BridgeHandle {
    let epoch_floor = initial_account.as_ref().map_or(0, |a| a.epoch);
    let shared = Arc::new(BridgeShared {
        shared_prefs,
        cache: Mutex::new(SnapshotCache {
            account: initial_account,
            epoch_floor,
            ..SnapshotCache::default()
        }),
        pending_show: Mutex::new(VecDeque::new()),
        client: Mutex::new(None),
        next_seq: Arc::new(AtomicU64::new(0)),
        daemon_session: daemon_session_id(),
        consumer_alive: AtomicBool::new(true),
    });
    #[cfg(unix)]
    let listener_bound = spawn_accept(shared.clone());
    #[cfg(not(unix))]
    let listener_bound = true;
    let consumer_shared = shared.clone();
    let spawned = std::thread::Builder::new()
        .name("ipc-bridge-consumer".into())
        .spawn(move || consumer_loop(rx, notifier, consumer_shared));
    if let Err(err) = spawned {
        crate::logger::log_error("gui::ipc_bridge::start", &err.to_string());
        shared.consumer_alive.store(false, Ordering::Release);
    }
    BridgeHandle {
        shared,
        listener_bound,
    }
}

/// Random-looking per-process id sent in `HelloAck` so a client can tell a
/// restarted daemon (fresh seq space) from the one it attached to.
fn daemon_session_id() -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    (nanos ^ ((std::process::id() as u64) << 32)) | 1
}

/// Everything the accept loop, consumer thread and per-client threads share.
struct BridgeShared {
    /// Live daemon-owner prefs (see [`SharedDaemonPrefs`]).
    shared_prefs: Arc<SharedDaemonPrefs>,
    cache: Mutex<SnapshotCache>,
    /// Shows requested by probe connections, consumed oldest-first by the
    /// daemon loop (which routes each through
    /// `BridgeHandle::request_show`). Each item is the thread to open, if
    /// any. A FIFO, not a single slot: a second threaded probe must not
    /// overwrite the first one's intent.
    pending_show: Mutex<VecDeque<Option<String>>>,
    /// The one attached viewer, if any (M1 is single-client).
    client: Mutex<Option<Arc<ClientHandle>>>,
    /// Daemon→GUI sequence source; the writer queue assigns from it.
    next_seq: Arc<AtomicU64>,
    daemon_session: u64,
    consumer_alive: AtomicBool,
}

impl BridgeShared {
    /// Consume and return the next sequence value (direct writes only;
    /// queued frames take theirs from the same counter inside the queue).
    fn take_seq(&self) -> u64 {
        self.next_seq.fetch_add(1, Ordering::SeqCst) + 1
    }
}

/// Latest known state replayed to a client on attach (ADR 0005: snapshot +
/// cached friends/mute/incoming-call), and the daemon's tray/KNOWN source.
#[derive(Default)]
struct SnapshotCache {
    account: Option<AccountInfo>,
    /// Merged latest threads for `threads_account` at `threads_epoch`.
    threads: Vec<Thread>,
    threads_account: String,
    threads_epoch: u64,
    /// Highest account epoch ever accepted. Monotonic for the cache's life
    /// (survives resets): events below it are stale generations.
    epoch_floor: u64,
    /// Logged-out tombstone: set by `LoggedOut` (which also raises
    /// `epoch_floor` to the live epoch the worker bumped on logout) and
    /// cleared by the next login/switch. While set, epoch-bearing snapshot
    /// events are ignored even at `epoch == epoch_floor`, so a stale
    /// generation cannot resurrect a ghost account via `ensure_account`.
    logged_out: bool,
    friends: Option<WireEvent>,
    mute: Option<WireEvent>,
    incoming_call: Option<WireEvent>,
    unread_total: usize,
}

impl SnapshotCache {
    /// Fold one worker event into the cache. Returns `true` when the thread
    /// list changed and the worker watch-lists should be republished.
    fn apply(&mut self, event: &GuiEvent) -> bool {
        match event {
            GuiEvent::LoginSuccess {
                name,
                uin,
                avatar,
            } => {
                // Live epoch: a delayed LoginSuccess for an old account is
                // rejected here.
                if crate::account_manager::active_uin() != *uin {
                    return false;
                }
                let epoch = crate::account_manager::account_epoch();
                if epoch < self.epoch_floor {
                    return false;
                }
                self.epoch_floor = self.epoch_floor.max(epoch);
                self.logged_out = false;
                let same = self.account.as_ref().is_some_and(|a| a.uin == *uin);
                if !same {
                    let had_threads = !self.threads.is_empty();
                    self.reset_threads();
                    self.account = Some(AccountInfo {
                        uin: uin.clone(),
                        name: name.clone(),
                        avatar: avatar.clone(),
                        send2me_id: String::new(),
                        is_logged_in: true,
                        expired: false,
                        epoch,
                    });
                    had_threads
                } else {
                    let account = self.account.as_mut().expect("checked above");
                    account.name = name.clone();
                    account.avatar = avatar.clone();
                    account.is_logged_in = true;
                    account.expired = false;
                    account.epoch = account.epoch.max(epoch);
                    false
                }
            }
            GuiEvent::StartupThreadsLoaded {
                account,
                epoch,
                threads,
                name,
                avatar,
                send2me_id,
                is_logged_in,
                expired,
            } => {
                if !self.accept_threads(account, *epoch) {
                    return false;
                }
                // Startup carries the worker's full identity: populate it
                // so the attach snapshot announces name/avatar/send2me.
                self.ensure_account_with_identity(
                    account,
                    *epoch,
                    name,
                    avatar.as_deref(),
                    send2me_id,
                    *is_logged_in,
                    *expired,
                );
                self.merge_threads(threads);
                self.recompute_unread();
                true
            }
            GuiEvent::ThreadsUpdated {
                account,
                epoch,
                threads,
            }
            | GuiEvent::LiveThreadsUpdated {
                account,
                epoch,
                threads,
            }
            | GuiEvent::SyncThreadsUpdated {
                account,
                epoch,
                threads,
            } => {
                if !self.accept_threads(account, *epoch) {
                    return false;
                }
                self.ensure_account(account, *epoch);
                self.merge_threads(threads);
                self.recompute_unread();
                true
            }
            GuiEvent::HistoryThreadsLoaded {
                threads,
                account_uin,
                epoch,
            } => {
                // Hydrated pages merge; a stale epoch must not roll back.
                if self.logged_out {
                    return false;
                }
                if !self.threads_account.is_empty() && self.threads_account != *account_uin {
                    return false;
                }
                if *epoch < self.threads_epoch.max(self.epoch_floor) {
                    return false;
                }
                if self.threads_account.is_empty() {
                    self.threads_account = account_uin.clone();
                }
                self.threads_epoch = (*epoch).max(self.threads_epoch);
                self.epoch_floor = (*epoch).max(self.epoch_floor);
                self.ensure_account(account_uin, *epoch);
                self.merge_threads(threads);
                self.recompute_unread();
                true
            }
            GuiEvent::FriendsLoaded {
                account,
                epoch,
                ids,
            } => {
                if self.is_stale_for(account, *epoch) {
                    return false;
                }
                self.friends = Some(WireEvent::FriendsLoaded {
                    account: account.clone(),
                    epoch: *epoch,
                    ids: ids.iter().cloned().collect(),
                });
                false
            }
            GuiEvent::MuteSnapshotSynced {
                account,
                epoch,
                mute_map,
            } => {
                if self.is_stale_for(account, *epoch) {
                    return false;
                }
                self.mute = Some(WireEvent::MuteSnapshotSynced {
                    account: account.clone(),
                    epoch: *epoch,
                    mute_map: mute_map.clone(),
                });
                false
            }
            GuiEvent::IncomingCall {
                call_id,
                caller_id,
                caller_name,
                is_video,
                is_group,
            } => {
                self.incoming_call = Some(WireEvent::IncomingCall {
                    call_id: *call_id,
                    caller_id: caller_id.clone(),
                    caller_name: caller_name.clone(),
                    is_video: *is_video,
                    is_group: *is_group,
                });
                false
            }
            GuiEvent::CallStateChanged(_) | GuiEvent::CallRejected { .. } => {
                self.incoming_call = None;
                false
            }
            GuiEvent::LoggedOut => {
                // The worker already bumped the live epoch: raise the floor
                // and tombstone until the next login/switch.
                self.epoch_floor =
                    self.epoch_floor.max(crate::account_manager::account_epoch());
                self.reset_threads();
                self.account = None;
                self.logged_out = true;
                true
            }
            GuiEvent::AccountSwitched {
                uin,
                epoch,
                name,
                avatar,
                send2me_id,
                threads,
            } => {
                if *epoch < self.epoch_floor {
                    return false;
                }
                self.reset_threads();
                self.threads_account = uin.clone();
                self.threads_epoch = *epoch;
                self.epoch_floor = (*epoch).max(self.epoch_floor);
                self.logged_out = false;
                self.account = Some(AccountInfo {
                    uin: uin.clone(),
                    name: name.clone(),
                    avatar: avatar.clone(),
                    send2me_id: send2me_id.clone(),
                    is_logged_in: true,
                    expired: false,
                    epoch: *epoch,
                });
                self.merge_threads(threads);
                self.recompute_unread();
                true
            }
            GuiEvent::SessionExpired(_) => {
                // Replayed on a later attach; LoginSuccess clears it.
                if let Some(account) = &mut self.account {
                    account.expired = true;
                }
                false
            }
            _ => false,
        }
    }

    /// Clear thread-derived state (account switch / logout / fresh login).
    /// The epoch floor deliberately survives: it is the cache-lifetime
    /// monotonic bound that rejects stale-generation replays after a reset.
    fn reset_threads(&mut self) {
        self.threads.clear();
        self.threads_account = String::new();
        self.threads_epoch = 0;
        self.friends = None;
        self.mute = None;
        self.incoming_call = None;
        self.unread_total = 0;
    }

    /// Whether a threads-bearing event may update the cache: first sighting
    /// and account switches always may; same-account events need an epoch
    /// that is not older than the cached one.
    fn accept_threads(&mut self, account: &str, epoch: u64) -> bool {
        if self.logged_out {
            // Strictly newer epoch proves a new generation.
            if epoch <= self.epoch_floor {
                return false;
            }
            self.logged_out = false;
        }
        if epoch < self.epoch_floor {
            return false;
        }
        if self.threads_account.is_empty() {
            self.threads_account = account.to_string();
            self.threads_epoch = epoch;
            self.epoch_floor = epoch;
            true
        } else if account != self.threads_account {
            self.reset_threads();
            self.threads_account = account.to_string();
            self.threads_epoch = epoch;
            self.epoch_floor = epoch;
            true
        } else if epoch >= self.threads_epoch {
            self.threads_epoch = epoch;
            self.epoch_floor = self.epoch_floor.max(epoch);
            true
        } else {
            false
        }
    }

    /// Events carrying an epoch below the cached thread epoch belong to a
    /// previous account generation and must not replay into a new attach.
    fn is_stale_for(&self, account: &str, epoch: u64) -> bool {
        self.logged_out
            || epoch < self.epoch_floor
            || (!self.threads_account.is_empty()
                && (account != self.threads_account || epoch < self.threads_epoch))
    }

    /// Make sure `account` describes `uin` at `epoch`, preserving profile
    /// fields (name/avatar/send2me) already learned for the same account.
    /// Used by thread events that carry no identity beyond account/epoch.
    fn ensure_account(&mut self, uin: &str, epoch: u64) {
        self.ensure_account_inner(uin, epoch, None);
    }

    /// Like [`Self::ensure_account`], but takes the authoritative Startup
    /// identity fields: they populate a fresh `AccountInfo` wholesale and
    /// overwrite the profile fields of the same account.
    #[allow(clippy::too_many_arguments)]
    fn ensure_account_with_identity(
        &mut self,
        uin: &str,
        epoch: u64,
        name: &str,
        avatar: Option<&str>,
        send2me_id: &str,
        is_logged_in: bool,
        expired: bool,
    ) {
        self.ensure_account_inner(
            uin,
            epoch,
            Some((name, avatar, send2me_id, is_logged_in, expired)),
        );
    }

    fn ensure_account_inner(
        &mut self,
        uin: &str,
        epoch: u64,
        identity: Option<(&str, Option<&str>, &str, bool, bool)>,
    ) {
        if uin.is_empty() {
            return;
        }
        self.epoch_floor = self.epoch_floor.max(epoch);
        match &mut self.account {
            Some(account) if account.uin == uin => {
                account.epoch = account.epoch.max(epoch);
                match identity {
                    Some((name, avatar, send2me_id, is_logged_in, expired)) => {
                        // Same-account update: only present fields overwrite
                        // (mirrors the GUI handler); a relayed event without
                        // identity never wipes the cached profile.
                        if !name.is_empty() {
                            account.name = name.to_string();
                        }
                        if let Some(avatar) = avatar {
                            account.avatar = Some(avatar.to_string());
                        }
                        if !send2me_id.is_empty() {
                            account.send2me_id = send2me_id.to_string();
                        }
                        account.is_logged_in = (account.is_logged_in || is_logged_in) && !expired;
                        if expired {
                            account.expired = true;
                        }
                    }
                    None => {
                        account.is_logged_in = true;
                    }
                }
            }
            slot => {
                let (name, avatar, send2me_id, is_logged_in, expired) = identity
                    .map(|(n, a, s, logged, exp)| {
                        (
                            n.to_string(),
                            a.map(str::to_string),
                            s.to_string(),
                            logged,
                            exp,
                        )
                    })
                    .unwrap_or_default();
                *slot = Some(AccountInfo {
                    uin: uin.to_string(),
                    name,
                    avatar,
                    send2me_id,
                    is_logged_in: is_logged_in || identity.is_none(),
                    expired,
                    epoch,
                });
            }
        }
    }

    /// Merge incoming threads into the cache the way the GUI merges them
    /// into its list: same-id threads update in place, new ids append.
    fn merge_threads(&mut self, updates: &[Thread]) {
        for incoming in updates {
            // Empty/"0" ids would poison the cache and every snapshot.
            if !valid_thread_id(&incoming.id) {
                continue;
            }
            if let Some(existing) = self.threads.iter_mut().find(|t| t.id == incoming.id) {
                crate::chat::merge_thread_into(existing, incoming.clone(), true);
                continue;
            }
            self.threads.push(incoming.clone());
        }
    }

    fn recompute_unread(&mut self) {
        self.unread_total = self
            .threads
            .iter()
            .filter(|t| !t.unread.is_muted())
            .map(|t| t.unread.count())
            .sum();
    }
}

/// Republish the worker's poll watch-lists from the cache — the daemon-side
/// equivalent of the GUI's `publish_known_threads` / `refresh_vanish_watch`.
/// Both lists are derivable from cached `Thread` fields: `(id, name,
/// is_group)` for KNOWN, and `vanish.enabled()` ids for VANISH.
fn publish_watch_lists(cache: &SnapshotCache) {
    if let Ok(mut known) = super::worker::KNOWN_THREADS.lock() {
        *known = (
            cache.threads_account.clone(),
            cache.threads_epoch,
            cache
                .threads
                .iter()
                .filter(|t| valid_thread_id(&t.id))
                .map(|t| (t.id.clone(), t.name.clone(), t.is_group))
                .collect(),
        );
    }
    if let Ok(mut watch) = super::worker::VANISH_THREADS.lock() {
        *watch = (
            cache.threads_account.clone(),
            cache.threads_epoch,
            cache
                .threads
                .iter()
                .filter(|t| valid_thread_id(&t.id))
                .filter(|t| t.vanish.as_ref().is_some_and(|v| v.enabled()))
                .map(|t| t.id.clone())
                .collect(),
        );
    }
}

/// Sole consumer of the daemon's `GuiEvent` channel (ADR 0005, D6).
fn consumer_loop(
    rx: mpsc::Receiver<GuiEvent>,
    mut notifier: Notifier,
    shared: Arc<BridgeShared>,
) {
    for event in rx.iter() {
        // A delayed LoginSuccess for a previous account must not reach the
        // viewer (or its notifications) either: the cache guard applies here.
        if let GuiEvent::LoginSuccess { uin, .. } = &event {
            if crate::account_manager::active_uin() != *uin {
                continue;
            }
        }
        notifier.handle(&event);
        {
            let mut cache = lock(&shared.cache);
            if cache.apply(&event) {
                publish_watch_lists(&cache);
            }
        }
        // Clear then stop: a detach racing this call-end may have resumed the
        // ring between the notifier's stop and the cache clear.
        if matches!(
            event,
            GuiEvent::CallStateChanged(_) | GuiEvent::CallRejected { .. }
        ) {
            super::daemon::stop_ringing();
        }
        // A viewer may have detached between the notifier call and the cache
        // store above: if the call is now cached with nobody attached, ring.
        // `start_ringing` is generation-based, so a duplicate is harmless.
        if matches!(event, GuiEvent::IncomingCall { .. })
            && shared.shared_prefs.ring_enabled()
            && !gui_attached()
        {
            super::daemon::start_ringing();
            if lock(&shared.cache).incoming_call.is_none() || gui_attached() {
                super::daemon::stop_ringing();
            }
        }
        let Some(wire) = WireEvent::from_gui_event(&event) else {
            continue;
        };
        let Some(slot) = current_client(&shared) else {
            continue;
        };
        // Chunk oversize thread lists at enqueue so no single frame nears
        // the wire cap; the writer drains between chunks.
        let msgs: Vec<ServerMsg> = chunk_wire_event(wire)
            .into_iter()
            .map(ServerMsg::Event)
            .collect();
        if slot.enqueue_many(msgs) == QueueOutcome::Overflow {
            // Slow viewer: disconnect rather than block the bridge thread.
            detach_client(&shared, slot.id);
        }
    }
    shared.consumer_alive.store(false, Ordering::Release);
    if let Some(slot) = current_client(&shared) {
        detach_client(&shared, slot.id);
    }
}

/// The attached client handle, if one holds the slot.
fn current_client(shared: &BridgeShared) -> Option<Arc<ClientHandle>> {
    lock(&shared.client).clone()
}

/// Release the client slot if it still belongs to `id`, clear the attached
/// flag, close its writer queue and shut its socket down. Idempotent.
fn detach_client(shared: &BridgeShared, id: u64) {
    let detached = {
        let mut slot = lock(&shared.client);
        match slot.as_ref() {
            Some(current) if current.id == id => {
                let taken = slot.take();
                // Under the slot lock: the flag always names the real owner.
                GUI_ATTACHED.store(false, Ordering::Release);
                taken
            }
            _ => None,
        }
    };
    if let Some(slot) = detached {
        slot.queue.close();
        let _ = slot.stream.shutdown(std::net::Shutdown::Both);
        // The viewer rung in-app and attach stopped the ring: resume it if a
        // call is still incoming. The recheck after starting also stops when
        // the call ended or a new viewer attached in between (it rings
        // in-app from then on), so no double ring survives the race.
        if shared.shared_prefs.ring_enabled() && lock(&shared.cache).incoming_call.is_some() {
            super::daemon::start_ringing();
            if lock(&shared.cache).incoming_call.is_none() || gui_attached() {
                super::daemon::stop_ringing();
            }
        }
    }
}

/// RAII detach: dropping the guard releases the client slot (id-checked, so
/// a stale guard never detaches a newer client). Held by `attach_connection`
/// for its whole life, so every early return path detaches exactly once.
struct DetachGuard {
    shared: Arc<BridgeShared>,
    id: u64,
}

impl DetachGuard {
    fn new(shared: Arc<BridgeShared>, id: u64) -> Self {
        Self { shared, id }
    }
}

impl Drop for DetachGuard {
    fn drop(&mut self) {
        detach_client(&self.shared, self.id);
    }
}

/// Record a probe's show request for the daemon loop to consume, oldest
/// first. A plain show never overwrites or erases a queued intent: any
/// queued intent (plain or threaded) already shows the window, so a plain
/// show arriving behind one is redundant and dropped. Threaded intents
/// always queue behind earlier ones, in arrival order.
fn enqueue_pending_show(shared: &BridgeShared, open_thread: Option<String>) {
    let target = open_thread.filter(|id| valid_thread_id(id));
    let mut queue = lock(&shared.pending_show);
    if target.is_none() && !queue.is_empty() {
        return;
    }
    queue.push_back(target);
}

/// Send `ShowWindow` / `OpenThread` to the attached client, if any.
/// Returns `true` when the request reached the client's queue.
fn forward_show(shared: &BridgeShared, open_thread: Option<String>, reply_focus: bool) -> bool {
    if !shared.consumer_alive.load(Ordering::Acquire) {
        return false;
    }
    let Some(slot) = current_client(shared) else {
        return false;
    };
    let msg = match open_thread {
        Some(thread_id) if valid_thread_id(&thread_id) => ServerMsg::OpenThread {
            thread_id,
            reply_focus,
        },
        _ => ServerMsg::ShowWindow,
    };
    match slot.enqueue(msg) {
        QueueOutcome::Queued(_) | QueueOutcome::Dropped => true,
        QueueOutcome::Closed | QueueOutcome::Overflow => {
            detach_client(shared, slot.id);
            false
        }
    }
}

/// Split one wire event into same-kind frames whose threaded payloads stay
/// under [`MAX_THREAD_CHUNK_BYTES`] (estimated by each thread's serialized
/// JSON length). Only the thread-list variants split; everything else is a
/// single frame. A thread larger than the budget travels alone in its own
/// frame (a thread is atomic on the wire).
fn chunk_wire_event(wire: WireEvent) -> Vec<WireEvent> {
    chunk_wire_event_with_budget(wire, MAX_THREAD_CHUNK_BYTES)
}

fn chunk_wire_event_with_budget(wire: WireEvent, budget: usize) -> Vec<WireEvent> {
    match wire {
        WireEvent::Threads {
            kind,
            account,
            epoch,
            threads,
            name,
            avatar,
            send2me_id,
            is_logged_in,
            expired,
        } => split_threads(threads, budget)
            .into_iter()
            .map(|threads| WireEvent::Threads {
                kind,
                account: account.clone(),
                epoch,
                threads,
                name: name.clone(),
                avatar: avatar.clone(),
                send2me_id: send2me_id.clone(),
                is_logged_in,
                expired,
            })
            .collect(),
        WireEvent::HistoryThreadsLoaded {
            threads,
            account_uin,
            epoch,
        } => split_threads(threads, budget)
            .into_iter()
            .map(|threads| WireEvent::HistoryThreadsLoaded {
                threads,
                account_uin: account_uin.clone(),
                epoch,
            })
            .collect(),
        other => vec![other],
    }
}

/// Greedily pack threads into chunks under `budget` estimated bytes
/// (serialized thread JSON plus a small per-frame overhead allowance).
/// An empty input still yields one empty chunk, preserving the original
/// single-frame behavior for empty lists.
fn split_threads(threads: Vec<Thread>, budget: usize) -> Vec<Vec<Thread>> {
    const FRAME_OVERHEAD: usize = 1024;
    let mut chunks: Vec<Vec<Thread>> = Vec::new();
    let mut cur: Vec<Thread> = Vec::new();
    let mut cur_bytes = FRAME_OVERHEAD;
    for thread in threads {
        let size = serde_json::to_vec(&thread).map_or(budget, |v| v.len());
        if !cur.is_empty() && cur_bytes.saturating_add(size) > budget {
            chunks.push(std::mem::take(&mut cur));
            cur_bytes = FRAME_OVERHEAD;
        }
        cur_bytes = cur_bytes.saturating_add(size);
        cur.push(thread);
    }
    if !cur.is_empty() || chunks.is_empty() {
        chunks.push(cur);
    }
    chunks
}

/// One attached viewer's outbound side: bounded queue, snapshot gate (keeps
/// the attach snapshot contiguous against live events), and a shutdown-only
/// socket clone so detach can force the reader/writer threads out.
struct ClientHandle {
    id: u64,
    queue: Arc<WriterQueue>,
    gate: Mutex<()>,
    stream: ipc::IpcStream,
}

impl ClientHandle {
    /// Enqueue a live frame; blocks only on the (short) snapshot gate, never
    /// on the socket. Overflow is reported so the caller can disconnect.
    fn enqueue(&self, msg: ServerMsg) -> QueueOutcome {
        let _gate = lock(&self.gate);
        self.queue.push(msg, true)
    }

    /// Enqueue the chunks of one logical event. Multi-chunk batches stream
    /// through without coalescing (coalescing would re-merge the chunks
    /// into the oversize frame chunking exists to avoid); a single frame
    /// keeps the normal superseding-coalesce behavior.
    fn enqueue_many(&self, msgs: Vec<ServerMsg>) -> QueueOutcome {
        let _gate = lock(&self.gate);
        self.queue.push_many(msgs, true)
    }

    /// Enqueue a snapshot frame. The caller holds the gate and the attach
    /// snapshot is exempt from the live bounds (it is finite and the writer
    /// drains concurrently).
    fn enqueue_snapshot(&self, msg: ServerMsg) -> QueueOutcome {
        self.queue.push(msg, false)
    }

    /// Enqueue a snapshot frame carrying a caller-reserved sequence (the
    /// hello ack body reports the sequence that follows it).
    fn enqueue_snapshot_seq(&self, seq: u64, msg: ServerMsg) -> QueueOutcome {
        self.queue.push_seq(seq, msg, false)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueueOutcome {
    Queued(u64),
    /// A stale `Threads` frame superseded by a queued same-account one:
    /// accepted but deliberately not queued.
    Dropped,
    Closed,
    Overflow,
}

/// FIFO between bridge/probe threads and the per-client writer thread.
struct WriterQueue {
    state: Mutex<QueueState>,
    ready: Condvar,
    next_seq: Arc<AtomicU64>,
}

struct QueueState {
    frames: VecDeque<QueuedFrame>,
    bytes: usize,
    last_seq: u64,
    closed: bool,
}

/// One queued frame: its envelope, serialized size for the byte bound, and
/// whether it is one chunk of a split logical event (never coalesced).
struct QueuedFrame {
    envelope: Envelope<ServerMsg>,
    bytes: usize,
    chunk: bool,
}

impl WriterQueue {
    fn new(next_seq: Arc<AtomicU64>) -> Self {
        Self {
            state: Mutex::new(QueueState {
                frames: VecDeque::new(),
                bytes: 0,
                last_seq: 0,
                closed: false,
            }),
            ready: Condvar::new(),
            next_seq,
        }
    }

    /// Assign the next sequence, serialize for the byte bound, and queue the
    /// frame. A new `Threads` event supersedes queued ones (coalescing):
    /// thread entries carried only by a superseded frame are union-merged
    /// into the new payload, so coalescing never silently drops a thread
    /// (the newest copy of each id wins). Frames of another account or kind,
    /// and chunk frames, are a different generation or logical event and are
    /// never drained. A frame older than a queued same-account frame is
    /// dropped instead of queued (see `push_inner`).
    fn push(&self, body: ServerMsg, bounded: bool) -> QueueOutcome {
        self.push_inner(body, bounded, true, false, None)
    }

    /// Enqueue a frame with a caller-reserved sequence (the hello ack must
    /// report the sequence that follows it).
    fn push_seq(&self, seq: u64, body: ServerMsg, bounded: bool) -> QueueOutcome {
        self.push_inner(body, bounded, false, false, Some(seq))
    }

    /// Enqueue every frame of one logical (chunked) event in order,
    /// returning the first non-`Queued` outcome. Multi-frame batches skip
    /// coalescing so chunk frames stay separate; the queue lock is taken
    /// and released per frame, so the writer drains between chunks and a
    /// list larger than the queue byte bound can still stream through.
    fn push_many(&self, bodies: Vec<ServerMsg>, bounded: bool) -> QueueOutcome {
        if bodies.len() <= 1 {
            return match bodies.into_iter().next() {
                Some(body) => self.push_inner(body, bounded, true, false, None),
                None => QueueOutcome::Closed,
            };
        }
        let mut last = QueueOutcome::Closed;
        for body in bodies {
            // Tagged as chunks so coalescing never re-merges them.
            last = self.push_inner(body, bounded, false, true, None);
            if matches!(last, QueueOutcome::Closed | QueueOutcome::Overflow) {
                return last;
            }
        }
        last
    }

    fn push_inner(
        &self,
        mut body: ServerMsg,
        bounded: bool,
        allow_coalesce: bool,
        chunk: bool,
        reserved_seq: Option<u64>,
    ) -> QueueOutcome {
        let mut state = lock(&self.state);
        if state.closed {
            return QueueOutcome::Closed;
        }
        let incoming = match &body {
            ServerMsg::Event(WireEvent::Threads {
                kind,
                account,
                epoch,
                ..
            }) => Some((*kind, account.clone(), *epoch)),
            _ => None,
        };
        if let Some((_, account, epoch)) = &incoming {
            // Stale-epoch drop: a queued same-account frame is newer, so
            // queueing this one could only overflow-disconnect the viewer.
            let stale = state.frames.iter().any(|queued| {
                matches!(
                    &queued.envelope.body,
                    ServerMsg::Event(WireEvent::Threads {
                        account: queued_account,
                        epoch: queued_epoch,
                        ..
                    }) if queued_account == account && queued_epoch > epoch
                )
            });
            if stale {
                return QueueOutcome::Dropped;
            }
        }
        let seq = match reserved_seq {
            Some(seq) => seq,
            None => self.next_seq.fetch_add(1, Ordering::SeqCst) + 1,
        };
        if let (Some((kind, account, _)), true) = (incoming, allow_coalesce) {
            let mut kept = VecDeque::with_capacity(state.frames.len());
            let mut drained: Vec<QueuedFrame> = Vec::new();
            let mut drained_bytes = 0usize;
            for frame in std::mem::take(&mut state.frames) {
                let superseded = !frame.chunk
                    && matches!(
                        &frame.envelope.body,
                        ServerMsg::Event(WireEvent::Threads {
                            kind: queued_kind,
                            account: queued_account,
                            ..
                        }) if *queued_kind == kind && *queued_account == account
                    );
                if superseded {
                    drained_bytes += frame.bytes;
                    drained.push(frame);
                } else {
                    kept.push_back(frame);
                }
            }
            state.frames = kept;
            state.bytes = state.bytes.saturating_sub(drained_bytes);
            let incoming_ids: HashSet<String> = match &body {
                ServerMsg::Event(WireEvent::Threads { threads, .. }) => threads
                    .iter()
                    .filter(|t| valid_thread_id(&t.id))
                    .map(|t| t.id.clone())
                    .collect(),
                _ => HashSet::new(),
            };
            let mut seen: HashSet<String> = HashSet::new();
            let mut carried_rev: Vec<Thread> = Vec::new();
            for frame in drained.iter().rev() {
                if let ServerMsg::Event(WireEvent::Threads { threads, .. }) = &frame.envelope.body {
                    for thread in threads.iter().rev() {
                        if !valid_thread_id(&thread.id)
                            || incoming_ids.contains(&thread.id)
                            || !seen.insert(thread.id.clone())
                        {
                            continue;
                        }
                        carried_rev.push(thread.clone());
                    }
                }
            }
            carried_rev.reverse();
            if let ServerMsg::Event(WireEvent::Threads { threads, .. }) = &mut body {
                let mut merged = carried_rev;
                merged.extend(threads.drain(..).filter(|t| valid_thread_id(&t.id)));
                *threads = merged;
            }
        }
        let envelope = Envelope {
            v: PROTOCOL_V,
            seq,
            body,
        };
        let bytes = serde_json::to_vec(&envelope).map_or(usize::MAX / 2, |v| v.len());
        if bounded
            && (state.frames.len() >= MAX_QUEUED_FRAMES
                || state.bytes.saturating_add(bytes) > MAX_QUEUED_BYTES)
        {
            return QueueOutcome::Overflow;
        }
        state.bytes += bytes;
        state.last_seq = seq;
        state.frames.push_back(QueuedFrame {
            envelope,
            bytes,
            chunk,
        });
        self.ready.notify_one();
        QueueOutcome::Queued(seq)
    }

    /// Pop the next frame, blocking until one arrives or the queue closes
    /// and drains.
    fn pop_blocking(&self) -> Option<QueuedFrame> {
        let mut state = lock(&self.state);
        loop {
            if let Some(frame) = state.frames.pop_front() {
                state.bytes = state.bytes.saturating_sub(frame.bytes);
                return Some(frame);
            }
            if state.closed {
                return None;
            }
            state = self
                .ready
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    fn close(&self) {
        lock(&self.state).closed = true;
        self.ready.notify_all();
    }

    fn last_seq(&self) -> u64 {
        lock(&self.state).last_seq
    }
}

/// Per-client writer thread: the only thread writing to the socket after
/// the handshake, so frames keep sequence order on the wire.
fn writer_loop(
    shared: Arc<BridgeShared>,
    id: u64,
    queue: Arc<WriterQueue>,
    mut stream: ipc::IpcStream,
    activity: Arc<ClientActivity>,
) {
    while let Some(frame) = queue.pop_blocking() {
        if ipc::write_envelope(&mut stream, &frame.envelope).is_err() {
            break;
        }
        activity.touch();
    }
    detach_client(&shared, id);
}

/// Drop a connection whose viewer went silent in both directions: a frozen
/// viewer process would otherwise pin the single-client slot forever. Any
/// inbound frame or successful outbound write counts as activity; the GUI
/// pings every 20 s while it receives nothing, so 60 s of total silence is
/// three missed pings. A dedicated thread (not a read timeout) keeps
/// `read_exact` framing intact: a `SO_RCVTIMEO` expiry mid-frame would
/// discard partial bytes.
fn watchdog_loop(activity: Arc<ClientActivity>, stream: ipc::IpcStream) {
    while !activity.stopped() {
        std::thread::sleep(WATCHDOG_TICK);
        if activity.stopped() {
            return;
        }
        if activity.stale() {
            crate::logger::log_error(
                "gui::ipc_bridge::watchdog",
                "ứng dụng khách không phản hồi; ngắt kết nối",
            );
            let _ = stream.shutdown(std::net::Shutdown::Both);
            return;
        }
    }
}

/// Bind the IPC listener (stale socket unlinked first; we hold the instance
/// lock, so the file can only be left over from a dead daemon) and serve.
#[cfg(unix)]
fn spawn_accept(shared: Arc<BridgeShared>) -> bool {
    let _ = std::fs::remove_file(ipc::daemon_endpoint());
    let listener = match ipc::bind_listener() {
        Ok(listener) => listener,
        Err(err) => {
            crate::logger::log_error("gui::ipc_bridge::bind", &err.to_string());
            return false;
        }
    };
    let spawned = std::thread::Builder::new()
        .name("ipc-bridge-accept".into())
        .spawn(move || {
            let mut accept_errors: u32 = 0;
            for stream in listener.incoming() {
                let stream = match stream {
                    Ok(stream) => {
                        accept_errors = 0;
                        stream
                    }
                    Err(err) => {
                        // Persistent errors (e.g. EMFILE) must not spin.
                        accept_errors = accept_errors.saturating_add(1);
                        let backoff = Duration::from_millis(100 * u64::from(accept_errors.min(10)))
                            .min(Duration::from_secs(1));
                        crate::logger::log_error(
                            "gui::ipc_bridge::accept",
                            &format!("{err}; thử lại sau {backoff:?}"),
                        );
                        std::thread::sleep(backoff);
                        continue;
                    }
                };
                let shared = shared.clone();
                let spawned = std::thread::Builder::new()
                    .name("ipc-bridge-conn".into())
                    .spawn(move || handle_connection(stream, shared));
                if let Err(err) = spawned {
                    crate::logger::log_error(
                        "gui::ipc_bridge::conn",
                        &err.to_string(),
                    );
                }
            }
        });
    if let Err(err) = spawned {
        crate::logger::log_error("gui::ipc_bridge::accept", &err.to_string());
        return false;
    }
    true
}

/// One connection: handshake (≤5 s) then probe or attach handling.
#[cfg(unix)]
fn handle_connection(stream: ipc::IpcStream, shared: Arc<BridgeShared>) {
    let Ok(mut reader) = stream.try_clone() else {
        return;
    };
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let _ = reader.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
    let _ = writer.set_write_timeout(Some(Duration::from_secs(5)));
    // Absolute handshake deadline + frame cap: a peer drip-feeding garbage
    // resets nothing, and at most 3 frames (good or bad) are tolerated.
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    let mut handshake_frames = 0usize;
    // A decode failure is recoverable: reply and keep reading for the Hello.
    let first = loop {
        handshake_frames += 1;
        if handshake_frames > 3 {
            return;
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return;
        };
        let _ = reader.set_read_timeout(Some(remaining));
        let _ = writer.set_write_timeout(Some(remaining));
        match ipc::read_envelope::<ClientMsg>(&mut reader) {
            Ok(envelope) => break envelope.body,
            Err(err) if err.kind() == std::io::ErrorKind::InvalidData => {
                if !handshake_reply(
                    &mut writer,
                    &shared,
                    deadline,
                    ServerMsg::Error {
                        code: ERR_UNKNOWN_MESSAGE.to_string(),
                        message: "Tin nhắn không xác định từ ứng dụng khách.".to_string(),
                    },
                ) {
                    return;
                }
                continue;
            }
            Err(err) if err.kind() == std::io::ErrorKind::Unsupported => {
                let _ = handshake_reply(
                    &mut writer,
                    &shared,
                    deadline,
                    ServerMsg::Error {
                        code: ERR_UNSUPPORTED_PROTOCOL.to_string(),
                        message: "Phiên bản giao thức không tương thích. Hãy khởi động lại ứng dụng."
                            .to_string(),
                    },
                );
                return;
            }
            Err(_) => return,
        }
    };
    let ClientMsg::Hello {
        protocol,
        client_version: _,
        wants_snapshot,
        want_show,
        open_thread,
    } = first
    else {
        return;
    };
    if protocol != PROTOCOL_V {
        let _ = handshake_reply(
            &mut writer,
            &shared,
            deadline,
            ServerMsg::Error {
                code: ERR_UNSUPPORTED_PROTOCOL.to_string(),
                message: "Phiên bản giao thức không tương thích. Hãy khởi động lại ứng dụng."
                    .to_string(),
            },
        );
        return;
    }
    if !wants_snapshot {
        probe_connection(reader, writer, &shared, open_thread, want_show);
        return;
    }
    if current_client(&shared).is_some() {
        if want_show
            || open_thread.as_deref().is_some_and(valid_thread_id)
        {
            forward_show(&shared, open_thread, false);
        }
        let _ = handshake_reply(
            &mut writer,
            &shared,
            deadline,
            ServerMsg::Error {
                code: ERR_BUSY.to_string(),
                message: "Một cửa sổ ctdozlite khác đang mở.".to_string(),
            },
        );
        return;
    }
    attach_connection(reader, writer, stream, shared, open_thread, want_show);
}

/// Wrap a body written directly on a connection thread (handshake replies,
/// not queued frames) in an envelope with the next sequence value.
#[cfg(unix)]
fn direct_envelope(shared: &BridgeShared, body: ServerMsg) -> Envelope<ServerMsg> {
    Envelope {
        v: PROTOCOL_V,
        seq: shared.take_seq(),
        body,
    }
}

/// Write one handshake reply bounded by the absolute deadline: the timeout is
/// recomputed here, right before the write, because the preceding read may
/// have consumed most of the window.
#[cfg(unix)]
fn handshake_reply(
    writer: &mut ipc::IpcStream,
    shared: &BridgeShared,
    deadline: Instant,
    body: ServerMsg,
) -> bool {
    let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
        return false;
    };
    let _ = writer.set_write_timeout(Some(remaining));
    ipc::write_envelope(writer, &direct_envelope(shared, body)).is_ok()
}

/// Probe connection (`wants_snapshot: false`): never attaches. Acknowledge
/// with the attached flag, record the show intent for the daemon loop, then
/// expect `Bye`/EOF; `Cmd` frames are dropped.
#[cfg(unix)]
fn probe_connection(
    mut reader: ipc::IpcStream,
    mut writer: ipc::IpcStream,
    shared: &BridgeShared,
    open_thread: Option<String>,
    want_show: bool,
) {
    let attached = current_client(shared).is_some();
    // Reserve the ack's sequence first: `next_seq` names the one after it.
    let seq = shared.take_seq();
    let ack = Envelope {
        v: PROTOCOL_V,
        seq,
        body: ServerMsg::HelloAck {
            protocol: PROTOCOL_V,
            server_version: env!("CARGO_PKG_VERSION").to_string(),
            daemon_session: shared.daemon_session,
            next_seq: seq + 1,
            client_attached: attached,
        },
    };
    if ipc::write_envelope(&mut writer, &ack).is_err() {
        return;
    }
    // Show intent is explicit: silent probes pass `false`. The show is
    // recorded as pending (the daemon loop routes it via `request_show`
    // with its spawn fallback) instead of being forwarded from here, so
    // probe handling never detaches a healthy client. The Ack-time
    // `attached` snapshot decides; races are covered by the spawn
    // fallback or by the new viewer itself.
    if want_show && attached {
        enqueue_pending_show(shared, open_thread);
    }
    loop {
        match ipc::read_envelope::<ClientMsg>(&mut reader) {
            Ok(envelope) => match envelope.body {
                ClientMsg::Bye => break,
                ClientMsg::Ping { nonce } => {
                    let pong = direct_envelope(shared, ServerMsg::Pong { nonce });
                    if ipc::write_envelope(&mut writer, &pong).is_err() {
                        break;
                    }
                }
                // Probes never attach or send commands.
                ClientMsg::Cmd(_) | ClientMsg::Hello { .. } => {}
            },
            Err(err) if err.kind() == std::io::ErrorKind::InvalidData => {
                // Recoverable: frame bytes were consumed exactly.
                let reply = direct_envelope(
                    shared,
                    ServerMsg::Error {
                        code: ERR_UNKNOWN_MESSAGE.to_string(),
                        message: "Tin nhắn không xác định từ ứng dụng khách.".to_string(),
                    },
                );
                if ipc::write_envelope(&mut writer, &reply).is_err() {
                    break;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            // InvalidInput (fatal oversize) and EOF/other errors close.
            Err(_) => break,
        }
    }
}

/// Attach connection: claim the single client slot, spawn the writer, replay
/// the snapshot (HelloAck, Begin, one frame per thread, End, then cached
/// friends/mute/incoming-call), then serve `Cmd`/`Ping` until `Bye`/EOF.
#[cfg(unix)]
fn attach_connection(
    mut reader: ipc::IpcStream,
    mut writer: ipc::IpcStream,
    shutdown_stream: ipc::IpcStream,
    shared: Arc<BridgeShared>,
    open_thread: Option<String>,
    want_show: bool,
) {
    // Dead consumer: the daemon loop is about to exit, just close.
    if !shared.consumer_alive.load(Ordering::Acquire) {
        return;
    }
    let id = NEXT_CLIENT_ID.fetch_add(1, Ordering::SeqCst);
    let queue = Arc::new(WriterQueue::new(shared.next_seq.clone()));
    let handle = Arc::new(ClientHandle {
        id,
        queue: queue.clone(),
        gate: Mutex::new(()),
        stream: shutdown_stream,
    });
    // Snapshot gate first (lock order: gate -> client/cache/queue; live
    // enqueue clones the handle and drops those locks before taking it).
    // Held across claim/spawn/cache/snapshot so no live event can slip in
    // ahead of the snapshot it postdates.
    let gate_guard = lock(&handle.gate);
    {
        let mut slot = lock(&shared.client);
        if slot.is_some() {
            // Lost a claim race: like the busy path, forward the show first.
            drop(slot);
            drop(gate_guard);
            if want_show
                || open_thread.as_deref().is_some_and(valid_thread_id)
            {
                forward_show(&shared, open_thread, false);
            }
            let _ = ipc::write_envelope(
                &mut writer,
                &direct_envelope(
                    &shared,
                    ServerMsg::Error {
                        code: ERR_BUSY.to_string(),
                        message: "Một cửa sổ ctdozlite khác đang mở.".to_string(),
                    },
                ),
            );
            return;
        }
        *slot = Some(handle.clone());
        // Stored under the slot lock (see `detach_client`).
        GUI_ATTACHED.store(true, Ordering::Release);
    }
    shared.shared_prefs.reset_epoch();
    // From here every path out detaches through the guard.
    let _detach_guard = DetachGuard::new(shared.clone(), id);
    // The viewer rings in-app now; a ring started before it attached ends.
    super::daemon::stop_ringing();

    let activity = Arc::new(ClientActivity::new());
    let writer_shared = shared.clone();
    let writer_activity = activity.clone();
    // The writer thread must never wedge forever on a dead socket.
    let _ = writer.set_write_timeout(Some(Duration::from_secs(5)));
    let spawned = std::thread::Builder::new()
        .name("ipc-bridge-writer".into())
        .spawn(move || writer_loop(writer_shared, id, queue, writer, writer_activity));
    if let Err(err) = spawned {
        crate::logger::log_error("gui::ipc_bridge::writer", &err.to_string());
        detach_client(&shared, id);
        return;
    }
    if !shared.consumer_alive.load(Ordering::Acquire) {
        // Consumer died while claiming; the guard detaches on return.
        return;
    }

    let (account, threads, friends, mute, incoming_call) = {
        let cache = lock(&shared.cache);
        (
            cache.account.clone(),
            cache.threads.clone(),
            cache.friends.clone(),
            cache.mute.clone(),
            cache.incoming_call.clone(),
        )
    };
    let total_threads = threads.len();
    let snapshot_ok = {
        // `gate_guard` is still held: no live event interleaves here.
        let hello_seq = shared.take_seq();
        let mut ok = matches!(
            handle.enqueue_snapshot_seq(
                hello_seq,
                ServerMsg::HelloAck {
                    protocol: PROTOCOL_V,
                    server_version: env!("CARGO_PKG_VERSION").to_string(),
                    daemon_session: shared.daemon_session,
                    next_seq: hello_seq + 1,
                    client_attached: false,
                }
            ),
            QueueOutcome::Queued(_)
        );
        if ok {
            ok = matches!(
                handle.enqueue_snapshot(ServerMsg::SnapshotBegin {
                    account,
                    total_threads,
                }),
                QueueOutcome::Queued(_)
            );
        }
        if ok {
            for thread in threads {
                if !matches!(
                    handle.enqueue_snapshot(ServerMsg::SnapshotThread { thread }),
                    QueueOutcome::Queued(_)
                ) {
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            let seq = handle.queue.last_seq();
            ok = matches!(
                handle.enqueue_snapshot(ServerMsg::SnapshotEnd { seq }),
                QueueOutcome::Queued(_)
            );
        }
        if ok {
            for cached in [friends, mute, incoming_call].into_iter().flatten() {
                if !matches!(
                    handle.enqueue_snapshot(ServerMsg::Event(cached)),
                    QueueOutcome::Queued(_)
                ) {
                    ok = false;
                    break;
                }
            }
        }
        ok
    };
    drop(gate_guard);
    if !snapshot_ok {
        detach_client(&shared, id);
        return;
    }

    // Inbound-idle watchdog (see `watchdog_loop`).
    if let Ok(watchdog_stream) = handle.stream.try_clone() {
        let watchdog_activity = activity.clone();
        if let Err(err) = std::thread::Builder::new()
            .name("ipc-bridge-watchdog".into())
            .spawn(move || watchdog_loop(watchdog_activity, watchdog_stream))
        {
            crate::logger::log_error("gui::ipc_bridge::watchdog", &err.to_string());
        }
    }
    let _ = reader.set_read_timeout(None);
    loop {
        match ipc::read_envelope::<ClientMsg>(&mut reader) {
            Ok(envelope) => {
                activity.touch();
                match envelope.body {
                    ClientMsg::Cmd(wire) => {
                        if let Some((epoch, prefs)) = wire.sync_daemon_prefs() {
                            if current_client(&shared).is_some_and(|client| client.id == id) {
                                shared.shared_prefs.offer(epoch, prefs);
                            }
                            continue;
                        }
                        let Some(cmd) = ipc::wire_cmd_to_worker(wire) else {
                            continue;
                        };
                        match super::worker::WORKER_TX.get() {
                            Some(tx) => {
                                let _ = tx.send(cmd);
                            }
                            None => {
                                // Worker not installed (shutdown race): tell
                                // the viewer instead of dropping silently.
                                if handle.enqueue(ServerMsg::Error {
                                    code: ERR_UNKNOWN_MESSAGE.to_string(),
                                    message: "Tiến trình nền chưa sẵn sàng nhận lệnh.".to_string(),
                                }) == QueueOutcome::Overflow
                                {
                                    break;
                                }
                            }
                        }
                    }
                    ClientMsg::Ping { nonce } => {
                        if handle.enqueue(ServerMsg::Pong { nonce }) == QueueOutcome::Overflow {
                            break;
                        }
                    }
                    ClientMsg::Bye => break,
                    ClientMsg::Hello { .. } => {}
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::InvalidData => {
                // Recoverable: reply through the queue (one socket writer).
                match handle.enqueue(ServerMsg::Error {
                    code: ERR_UNKNOWN_MESSAGE.to_string(),
                    message: "Tin nhắn không xác định từ ứng dụng khách.".to_string(),
                }) {
                    QueueOutcome::Queued(_) | QueueOutcome::Dropped => continue,
                    QueueOutcome::Closed | QueueOutcome::Overflow => break,
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            // InvalidInput (fatal oversize) and EOF/other errors close.
            Err(_) => break,
        }
    }
    activity.request_stop();
    detach_client(&shared, id);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::SnapshotKind;

    fn thread_with_preview(id: &str, preview_len: usize) -> Thread {
        Thread {
            id: id.to_string(),
            preview: "x".repeat(preview_len),
            ..Default::default()
        }
    }

    #[test]
    fn startup_event_populates_cache_account_identity() {
        let mut cache = SnapshotCache::default();
        let changed = cache.apply(&GuiEvent::StartupThreadsLoaded {
            account: "123".to_string(),
            epoch: 7,
            threads: vec![thread_with_preview("t1", 0)],
            name: "An".to_string(),
            avatar: Some("a.png".to_string()),
            send2me_id: "s2m".to_string(),
            is_logged_in: true,
            expired: false,
        });
        assert!(changed);
        let account = cache.account.expect("cache account populated");
        assert_eq!(account.uin, "123");
        assert_eq!(account.name, "An");
        assert_eq!(account.avatar.as_deref(), Some("a.png"));
        assert_eq!(account.send2me_id, "s2m");
        assert!(account.is_logged_in);
        assert!(!account.expired);
        assert_eq!(account.epoch, 7);
    }

    #[test]
    fn chunk_wire_event_splits_oversize_thread_lists() {
        // ~600 bytes of serialized thread each, budget fits about two.
        let threads: Vec<Thread> = (0..5)
            .map(|i| thread_with_preview(&format!("t{i}"), 400))
            .collect();
        let wire = WireEvent::Threads {
            kind: SnapshotKind::Normal,
            account: "123".to_string(),
            epoch: 4,
            threads,
            name: String::new(),
            avatar: None,
            send2me_id: String::new(),
            is_logged_in: false,
            expired: false,
        };
        let chunks = chunk_wire_event_with_budget(wire, 2048);
        assert!(chunks.len() > 1, "oversize list must split: {}", chunks.len());
        let total: usize = chunks
            .iter()
            .map(|c| match c {
                WireEvent::Threads { threads, .. } => threads.len(),
                other => panic!("expected Threads chunk, got {other:?}"),
            })
            .sum();
        assert_eq!(total, 5, "no thread may be lost across chunks");

        let hist = WireEvent::HistoryThreadsLoaded {
            threads: (0..5)
                .map(|i| thread_with_preview(&format!("t{i}"), 400))
                .collect(),
            account_uin: "123".to_string(),
            epoch: 4,
        };
        let chunks = chunk_wire_event_with_budget(hist, 2048);
        assert!(chunks.len() > 1);
    }

    fn threads_msg(kind: SnapshotKind, account: &str, epoch: u64, ids: &[&str]) -> ServerMsg {
        ServerMsg::Event(WireEvent::Threads {
            kind,
            account: account.to_string(),
            epoch,
            threads: ids
                .iter()
                .map(|id| Thread {
                    id: (*id).to_string(),
                    ..Default::default()
                })
                .collect(),
            name: String::new(),
            avatar: None,
            send2me_id: String::new(),
            is_logged_in: false,
            expired: false,
        })
    }

    fn test_shared() -> BridgeShared {
        BridgeShared {
            shared_prefs: Arc::new(SharedDaemonPrefs::new(sample_prefs())),
            cache: Mutex::new(SnapshotCache::default()),
            pending_show: Mutex::new(VecDeque::new()),
            client: Mutex::new(None),
            next_seq: Arc::new(AtomicU64::new(0)),
            daemon_session: 1,
            consumer_alive: AtomicBool::new(true),
        }
    }

    fn sample_prefs() -> DaemonPrefs {
        DaemonPrefs {
            enable_notifications: true,
            sound: true,
            tray_bubble_mode: super::super::TrayBubbleMode::Full,
            muted_threads: std::collections::HashMap::new(),
            hidden_threads: std::collections::BTreeSet::new(),
            preview_hidden_threads: std::collections::BTreeSet::new(),
            privacy_blockers: crate::ipc::PrivacyBlockers::default(),
            app_locked: false,
            hide_when_locked: false,
            dnd_until: 0,
        }
    }

    #[test]
    fn prefs_epoch_guard_drops_stale_and_accepts_duplicate() {
        let cell = SharedDaemonPrefs::new(sample_prefs());
        assert!(cell.offer(0, sample_prefs()), "epoch 0 must not lock out");
        let mut newer = sample_prefs();
        newer.enable_notifications = false;
        assert!(cell.offer(5, newer.clone()));
        assert!(cell.offer(5, newer.clone()), "an exact repeat is idempotent");
        assert!(!cell.offer(4, sample_prefs()), "stale epoch is dropped");
        let (_, applied) = cell.changed_since(None).expect("applied prefs");
        assert!(!applied.enable_notifications, "the newest prefs stay applied");
        cell.reset_epoch();
        assert!(
            cell.offer(1, sample_prefs()),
            "the first sync after attach always applies"
        );
    }

    #[test]
    fn prefs_revision_advances_only_on_accepted_syncs() {
        let cell = SharedDaemonPrefs::new(sample_prefs());
        let (revision, _) = cell.changed_since(None).expect("initial prefs");
        assert!(cell.changed_since(Some(revision)).is_none());
        assert!(cell.offer(3, sample_prefs()));
        assert!(cell.offer(3, sample_prefs()));
        let (next, _) = cell.changed_since(Some(revision)).expect("new revision");
        assert_eq!(next, revision + 1, "a duplicate epoch must not bump it");
        assert!(!cell.offer(2, sample_prefs()));
        assert!(cell.changed_since(Some(next)).is_none());
    }

    #[test]
    fn tray_dnd_provenance_tracks_set_and_sync_times() {
        let cell = SharedDaemonPrefs::new(sample_prefs());
        assert!(cell.offer_at(5, sample_prefs(), 1_000));
        cell.note_tray_dnd(4_600, 1_100);
        assert_eq!(cell.tray_provenance(), (4_600, 1_100, Some(5), 1));
        assert_eq!(cell.sync_provenance(), (Some(5), 1_000));
        assert!(cell.offer_at(6, sample_prefs(), 1_200));
        cell.note_tray_dnd(0, 1_300);
        assert_eq!(cell.tray_provenance(), (0, 1_300, Some(6), 2));
        cell.reset_epoch();
        assert_eq!(cell.tray_provenance().2, None);
    }

    #[test]
    fn tombstone_clears_only_on_strictly_newer_threads_epoch() {
        let mut cache = SnapshotCache {
            epoch_floor: 5,
            logged_out: true,
            ..SnapshotCache::default()
        };
        assert!(!cache.accept_threads("123", 5));
        assert!(cache.logged_out, "floor epoch must stay tombstoned");
        assert!(cache.accept_threads("123", 6));
        assert!(!cache.logged_out, "newer epoch proves a new generation");
    }

    #[test]
    fn identity_update_preserves_absent_fields() {
        let mut cache = SnapshotCache::default();
        cache.ensure_account_with_identity("123", 3, "An", Some("a.png"), "s2m", true, false);
        cache.ensure_account_with_identity("123", 3, "", None, "", false, false);
        let account = cache.account.expect("account kept");
        assert_eq!(account.name, "An");
        assert_eq!(account.avatar.as_deref(), Some("a.png"));
        assert_eq!(account.send2me_id, "s2m");
        assert!(account.is_logged_in, "logged-in state is monotone");
    }

    #[test]
    fn queue_coalesces_only_same_account_and_kind() {
        let queue = WriterQueue::new(Arc::new(AtomicU64::new(0)));
        assert!(matches!(
            queue.push(threads_msg(SnapshotKind::Normal, "a", 5, &["t1"]), true),
            QueueOutcome::Queued(_)
        ));
        assert!(matches!(
            queue.push(threads_msg(SnapshotKind::Normal, "a", 5, &["t2"]), true),
            QueueOutcome::Queued(_)
        ));
        assert!(matches!(
            queue.push(threads_msg(SnapshotKind::Normal, "b", 5, &["x"]), true),
            QueueOutcome::Queued(_)
        ));
        assert!(matches!(
            queue.push(threads_msg(SnapshotKind::Live, "a", 5, &["t3"]), true),
            QueueOutcome::Queued(_)
        ));
        let state = lock(&queue.state);
        let bodies: Vec<_> = state.frames.iter().map(|f| &f.envelope.body).collect();
        assert_eq!(bodies.len(), 3, "only the two Normal/a frames merged");
        let merged: Vec<&str> = match bodies[0] {
            ServerMsg::Event(WireEvent::Threads { threads, .. }) => {
                threads.iter().map(|t| t.id.as_str()).collect()
            }
            other => panic!("expected Threads, got {other:?}"),
        };
        assert_eq!(merged, ["t1", "t2"]);
        assert!(matches!(
            bodies[1],
            ServerMsg::Event(WireEvent::Threads { account, .. }) if account == "b"
        ));
        assert!(matches!(
            bodies[2],
            ServerMsg::Event(WireEvent::Threads {
                kind: SnapshotKind::Live,
                ..
            })
        ));
    }

    #[test]
    fn queue_never_coalesces_chunk_frames() {
        let queue = WriterQueue::new(Arc::new(AtomicU64::new(0)));
        let chunks = vec![
            threads_msg(SnapshotKind::Normal, "a", 5, &["t1"]),
            threads_msg(SnapshotKind::Normal, "a", 5, &["t2"]),
        ];
        assert!(matches!(
            queue.push_many(chunks, true),
            QueueOutcome::Queued(_)
        ));
        assert!(matches!(
            queue.push(threads_msg(SnapshotKind::Normal, "a", 5, &["t3"]), true),
            QueueOutcome::Queued(_)
        ));
        let state = lock(&queue.state);
        let ids: Vec<String> = state
            .frames
            .iter()
            .flat_map(|frame| match &frame.envelope.body {
                ServerMsg::Event(WireEvent::Threads { threads, .. }) => {
                    threads.iter().map(|t| t.id.clone()).collect::<Vec<_>>()
                }
                _ => Vec::new(),
            })
            .collect();
        assert_eq!(ids, ["t1", "t2", "t3"], "chunk frames stay separate");
        assert!(state.frames.iter().take(2).all(|f| f.chunk));
        assert!(!state.frames[2].chunk);
    }

    #[test]
    fn queue_drops_stale_threads_frame() {
        let queue = WriterQueue::new(Arc::new(AtomicU64::new(0)));
        assert!(matches!(
            queue.push(threads_msg(SnapshotKind::Normal, "a", 9, &["t1"]), true),
            QueueOutcome::Queued(_)
        ));
        assert_eq!(
            queue.push(threads_msg(SnapshotKind::Normal, "a", 8, &["t2"]), true),
            QueueOutcome::Dropped
        );
        assert_eq!(lock(&queue.state).frames.len(), 1);
    }

    #[test]
    fn pending_show_keeps_threaded_intents_in_order() {
        let handle = BridgeHandle {
            shared: Arc::new(test_shared()),
            listener_bound: true,
        };
        enqueue_pending_show(&handle.shared, Some("t1".to_string()));
        enqueue_pending_show(&handle.shared, None);
        enqueue_pending_show(&handle.shared, Some("t2".to_string()));
        assert_eq!(handle.pending_show(), Some(Some("t1".to_string())));
        let expected = handle.pending_show();
        handle.clear_pending_show(&expected);
        assert_eq!(handle.pending_show(), Some(Some("t2".to_string())));
        handle.clear_pending_show(&Some(None));
        assert_eq!(
            handle.pending_show(),
            Some(Some("t2".to_string())),
            "a stale compare-and-clear keeps the queued intent"
        );
    }

    #[test]
    fn chunk_wire_event_keeps_small_and_empty_lists_single() {
        let small = WireEvent::Threads {
            kind: SnapshotKind::Live,
            account: "123".to_string(),
            epoch: 4,
            threads: vec![thread_with_preview("t1", 0)],
            name: String::new(),
            avatar: None,
            send2me_id: String::new(),
            is_logged_in: false,
            expired: false,
        };
        assert_eq!(chunk_wire_event(small).len(), 1);

        let empty = WireEvent::Threads {
            kind: SnapshotKind::Normal,
            account: "123".to_string(),
            epoch: 4,
            threads: vec![],
            name: String::new(),
            avatar: None,
            send2me_id: String::new(),
            is_logged_in: false,
            expired: false,
        };
        assert_eq!(chunk_wire_event(empty).len(), 1);
    }
}
