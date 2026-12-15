//! Typed, `sync_id`-keyed Sync V2 session state machine and Idle/Active timer engine.
//!
//! Replaces legacy Vietnamese-string status polling with structured session steps,
//! bounded out-of-order batch preflight ordering, `tokio::sync::watch` progress
//! snapshots, and deterministic Idle/Active `BatchWaitTimer` pause/resume math
//! matching Zalo PC's `shared-worker` (`9885-9909`) and `main-startup` (`86501`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use tokio::sync::watch;

use crate::chat::SyncControlEventV2;
use crate::sync_v2_crypto::{Sync2SessionRecord, SyncCurveKeyPair};

/// Initial connect/confirmation timeout before mobile acknowledges a sync request (`10 s`).
///
/// Subsequent sessions created after the first confirmation in the same user sync
/// session use `0 ms` and transition directly to [`SYNC_BATCH_TIMEOUT_MS`].
pub const SYNC_CONNECT_TIMEOUT_MS: u64 = 10_000;

/// Per-batch receive timeout while mobile is actively uploading chunks (`30 s`).
pub const SYNC_BATCH_TIMEOUT_MS: u64 = 30_000;

/// Extended timeout after sending a mobile wakeup (`cmd 592`) request (`180 s`).
pub const SYNC_WAKEUP_TIMEOUT_MS: u64 = 180_000;

/// Maximum wait for `batchType == 2` (`MetadataEmbedded`) to produce a [`Sync2SessionRecord`] (`60 s`).
pub const SYNC_SESSION_RECORD_TIMEOUT_MS: u64 = 60_000;

/// Minimum remaining batch-wait floor when resuming after mobile `Idle` -> `Active` (`10 s`).
pub const SYNC_IDLE_RESUME_FLOOR_MS: u64 = 10_000;

/// Hard upper bound on buffered out-of-order batches per `sync_id`.
pub const MAX_PENDING_BATCHES: usize = 512;

/// Sync V2 message batch wire type (`batchType == 1`).
pub const BATCH_TYPE_MESSAGE: u8 = 1;

/// Sync V2 metadata-embedded batch wire type (`batchType == 2`).
pub const BATCH_TYPE_METADATA_EMBEDDED: u8 = 2;

/// Server error code indicating Sync V2 is unavailable and should fall back to V1 immediately.
pub const SYNC_V2_FALLBACK_ERR_211: i32 = 211;

/// Alternate server error code triggering immediate V1 fallback without burning connect timeout.
pub const SYNC_V2_FALLBACK_ERR_1034: i32 = 1034;

/// Lifecycle step of a Sync V2 session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncSessionStep {
    /// Session created locally, request not yet acknowledged by server.
    Idle,
    /// `cmd 590` / `12888` request acknowledged; waiting for mobile confirmation or batches.
    Requested,
    /// Mobile displayed the user confirmation prompt (`status == 3`).
    WaitingConfirm,
    /// User confirmed (or bypass-confirmed); mobile is preparing batches (`status == 4 | 5`).
    Preparing,
    /// Receiving encrypted Sync V2 batches (`upload_batch`).
    ReceivingBackup,
    /// All batches (`0..total_batches`) received for this session.
    Fulfilled,
    /// Server signalled immediate fallback to legacy V1 phone backup.
    FallbackV1,
    /// User cancelled sync locally or on mobile (`status == 7`).
    Cancelled,
    /// User rejected sync confirmation on mobile (`status == 6`).
    Rejected,
    /// Session failed with a typed failure reason.
    Failed(SyncFailureReason),
    /// Session disposed and ephemeral key material released.
    Released,
}

impl SyncSessionStep {
    /// Returns `true` when all expected batches have been received.
    #[must_use]
    pub fn is_fulfilled(&self) -> bool {
        matches!(self, Self::Fulfilled)
    }

    /// Returns `true` when the session has already passed mobile confirmation.
    #[must_use]
    pub fn already_confirmed(&self) -> bool {
        matches!(
            self,
            Self::Preparing | Self::ReceivingBackup | Self::Fulfilled
        )
    }

    /// Returns `true` when the session has been released.
    #[must_use]
    pub fn already_released(&self) -> bool {
        matches!(self, Self::Released)
    }

    /// Returns `true` for any terminal step that ignores further control events.
    #[must_use]
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Fulfilled
                | Self::FallbackV1
                | Self::Cancelled
                | Self::Rejected
                | Self::Failed(_)
                | Self::Released
        )
    }
}

/// Typed failure reason for Sync V2 session termination and diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncFailureReason {
    /// Mobile did not confirm or respond within `SYNC_CONNECT_TIMEOUT_MS`.
    ConnectTimeout,
    /// Next encrypted batch did not arrive within `SYNC_BATCH_TIMEOUT_MS`.
    BatchTimeout,
    /// Mobile did not resume after `cmd 592` wakeup within `SYNC_WAKEUP_TIMEOUT_MS`.
    WakeupTimeout,
    /// `batchType == 2` metadata session record did not arrive within `SYNC_SESSION_RECORD_TIMEOUT_MS`.
    SessionRecordTimeout,
    /// User explicitly rejected sync on mobile.
    UserRejected,
    /// User cancelled sync on desktop or mobile.
    UserCancelled,
    /// Master mobile device is busy restoring or running another sync.
    MobileBusy,
    /// Master mobile device reported insufficient storage (`status == 9`).
    MobileLowStorage,
    /// Master mobile device logged out (`status == 10`).
    MobileLogout,
    /// Underlying WebSocket transport closed while awaiting a response.
    SocketClosed,
    /// Protocol or server error code (`err != 0`).
    ProtocolError(i32),
    /// Cryptographic decryption or verification failure.
    CryptoError,
}

/// Immutable progress snapshot broadcast over `tokio::sync::watch`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncProgressSnapshot {
    /// Session identifier (`syncId`).
    pub sync_id: String,
    /// Current lifecycle step.
    pub step: SyncSessionStep,
    /// Distinct batch indices received so far.
    pub received_batches: u32,
    /// Total expected batches (`last_idx + 1`) once `is_last` is observed.
    pub total_batches: Option<u32>,
    /// Cumulative count of messages imported into local storage for this session.
    pub imported_messages: usize,
    /// Whether the master mobile device is currently reported `Idle`.
    pub mobile_idle: bool,
    /// Failure reason when the session failed, fell back, or was rejected/cancelled.
    pub failure_reason: Option<SyncFailureReason>,
}

/// Buffered Sync V2 batch metadata awaiting ordered download/decryption.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingSyncBatch {
    /// Session identifier (`syncId`).
    pub sync_id: String,
    /// Server-provided encrypted batch download URL.
    pub url: String,
    /// Wire batch type (`1` = message, `2` = metadata embedded).
    pub batch_type: u8,
    /// Zero-based batch sequence index.
    pub idx: u32,
    /// Whether the server flagged this batch as the final index (`total_batches = idx + 1`).
    pub is_last: bool,
}

/// Timeout configuration for a Sync V2 session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncSessionOptions {
    /// Connect/confirmation timeout (`0` for subsequent sessions after first confirm).
    pub connect_timeout_ms: u64,
    /// Active batch receive timeout.
    pub batch_timeout_ms: u64,
    /// Wakeup wait timeout after `cmd 592`.
    pub wakeup_timeout_ms: u64,
    /// Timeout while awaiting `Sync2SessionRecord` from `batchType == 2`.
    pub session_record_timeout_ms: u64,
    /// Whether mobile `Idle` -> `Active` pauses/resumes batch wait with the `10 s` floor.
    pub keep_batch_wait_across_idle: bool,
}

impl Default for SyncSessionOptions {
    fn default() -> Self {
        Self {
            connect_timeout_ms: SYNC_CONNECT_TIMEOUT_MS,
            batch_timeout_ms: SYNC_BATCH_TIMEOUT_MS,
            wakeup_timeout_ms: SYNC_WAKEUP_TIMEOUT_MS,
            session_record_timeout_ms: SYNC_SESSION_RECORD_TIMEOUT_MS,
            keep_batch_wait_across_idle: true,
        }
    }
}

impl SyncSessionOptions {
    /// Returns options for a subsequent session created after a prior session confirmed
    /// in the same user sync session (`connect_timeout_ms = 0`).
    #[must_use]
    pub fn for_subsequent_session(mut self) -> Self {
        self.connect_timeout_ms = 0;
        self
    }
}

/// Active timer category armed on [`BatchWaitTimer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchWaitKind {
    /// Waiting for mobile to acknowledge or confirm (`ConnectTimeout`).
    Connect,
    /// Waiting for the next encrypted batch (`BatchTimeout`).
    Batch,
    /// Waiting for mobile to wake up after `cmd 592` (`WakeupTimeout`).
    Wakeup,
}

impl BatchWaitKind {
    /// Maps this timer category to its corresponding [`SyncFailureReason`].
    #[must_use]
    pub const fn failure_reason(self) -> SyncFailureReason {
        match self {
            Self::Connect => SyncFailureReason::ConnectTimeout,
            Self::Batch => SyncFailureReason::BatchTimeout,
            Self::Wakeup => SyncFailureReason::WakeupTimeout,
        }
    }
}

/// Computes the resumed batch-wait duration (in milliseconds) after mobile transitions
/// from `Idle` back to `Active`.
///
/// Mirrors Zalo PC `shared-worker` (`9885-9909`):
/// `floor = min(10_000, timeout); rem = timeout - spent; if rem >= floor { rem } else { max(0, min(floor, timeout + floor - spent)) }`.
#[must_use]
pub fn compute_resumed_batch_wait_ms(batch_timeout_ms: u64, spent_ms: u64) -> u64 {
    let floor = SYNC_IDLE_RESUME_FLOOR_MS.min(batch_timeout_ms);
    if batch_timeout_ms >= spent_ms.saturating_add(floor) {
        batch_timeout_ms.saturating_sub(spent_ms)
    } else {
        batch_timeout_ms
            .saturating_add(floor)
            .saturating_sub(spent_ms)
            .min(floor)
    }
}

/// Deterministic Idle/Active batch-wait timer for a Sync V2 session.
///
/// Supports explicit `now: Instant` entry points (`start_at`, `pause_at`, `resume_at`,
/// `expired_kind_at`) for deterministic testing alongside `Instant::now()` convenience wrappers.
#[derive(Debug, Clone)]
pub struct BatchWaitTimer {
    batch_timeout_ms: u64,
    keep_batch_wait_across_idle: bool,
    active_kind: Option<BatchWaitKind>,
    started_at: Option<Instant>,
    current_limit_ms: u64,
    spent_ms: u64,
    paused: bool,
    resumed: bool,
}

impl Default for BatchWaitTimer {
    fn default() -> Self {
        Self::new(SYNC_BATCH_TIMEOUT_MS, true)
    }
}

impl BatchWaitTimer {
    /// Creates a disarmed timer with the given batch timeout and Idle/Active retention flag.
    #[must_use]
    pub fn new(batch_timeout_ms: u64, keep_batch_wait_across_idle: bool) -> Self {
        Self {
            batch_timeout_ms,
            keep_batch_wait_across_idle,
            active_kind: None,
            started_at: None,
            current_limit_ms: 0,
            spent_ms: 0,
            paused: false,
            resumed: false,
        }
    }

    /// Starts a fresh wait window at `now`, resetting any prior Idle/Active accounting.
    pub fn start_at(&mut self, kind: BatchWaitKind, timeout_ms: u64, now: Instant) {
        self.spent_ms = 0;
        self.paused = false;
        self.resumed = false;
        self.arm_at(kind, timeout_ms, now);
    }

    /// Starts a fresh wait window using the current monotonic clock.
    pub fn start(&mut self, kind: BatchWaitKind, timeout_ms: u64) {
        self.start_at(kind, timeout_ms, Instant::now());
    }

    /// Arms a wait window at `now` without resetting `spent_ms` or `resumed`.
    pub fn arm_at(&mut self, kind: BatchWaitKind, timeout_ms: u64, now: Instant) {
        self.active_kind = Some(kind);
        self.started_at = Some(now);
        self.current_limit_ms = timeout_ms;
    }

    /// Disarms the currently armed wait window.
    pub fn clear(&mut self) {
        self.active_kind = None;
        self.started_at = None;
        self.current_limit_ms = 0;
    }

    /// Pauses an active `Batch` wait window at `now` when mobile enters `Idle`.
    ///
    /// Returns `true` if the pause was handled (or was already paused), or `false` if
    /// Idle retention is disabled or the active timer is not a `Batch` timer.
    pub fn pause_at(&mut self, now: Instant) -> bool {
        if !self.keep_batch_wait_across_idle {
            return false;
        }
        if self.paused {
            return true;
        }
        if self.active_kind != Some(BatchWaitKind::Batch) {
            return false;
        }
        if let Some(started) = self.started_at {
            let elapsed_ms = now
                .saturating_duration_since(started)
                .as_millis()
                .min(u128::from(u64::MAX)) as u64;
            self.spent_ms = self.spent_ms.saturating_add(elapsed_ms);
        }
        self.paused = true;
        self.clear();
        true
    }

    /// Pauses an active `Batch` wait window using the current monotonic clock.
    pub fn pause(&mut self) -> bool {
        self.pause_at(Instant::now())
    }

    /// Resumes a paused `Batch` wait window at `now` when mobile returns to `Active`.
    ///
    /// Returns `Some(wait_ms)` when a paused timer was resumed (or an already-resumed timer
    /// is kept running), and `None` when the caller should start a fresh batch timeout.
    pub fn resume_at(&mut self, now: Instant) -> Option<u64> {
        if !self.keep_batch_wait_across_idle {
            return None;
        }
        if !self.paused {
            return if self.resumed {
                self.remaining_ms_at(now).or(Some(0))
            } else {
                None
            };
        }
        let wait_ms = compute_resumed_batch_wait_ms(self.batch_timeout_ms, self.spent_ms);
        self.paused = false;
        self.resumed = true;
        self.arm_at(BatchWaitKind::Batch, wait_ms, now);
        Some(wait_ms)
    }

    /// Resumes a paused `Batch` wait window using the current monotonic clock.
    pub fn resume(&mut self) -> Option<u64> {
        self.resume_at(Instant::now())
    }

    /// Returns whether the timer is currently paused due to mobile `Idle`.
    #[must_use]
    pub fn is_paused(&self) -> bool {
        self.paused
    }

    /// Returns whether this wait window has been resumed from mobile `Idle`.
    #[must_use]
    pub fn is_resumed(&self) -> bool {
        self.resumed
    }

    /// Returns the accumulated active wait time (in milliseconds) spent before pausing.
    #[must_use]
    pub fn spent_ms(&self) -> u64 {
        self.spent_ms
    }

    /// Returns the currently armed timer category, if any.
    #[must_use]
    pub fn active_kind(&self) -> Option<BatchWaitKind> {
        self.active_kind
    }

    /// Returns the configured limit (in milliseconds) of the currently armed window.
    #[must_use]
    pub fn current_limit_ms(&self) -> u64 {
        self.current_limit_ms
    }

    /// Returns the monotonic deadline of the currently armed window, if any.
    #[must_use]
    pub fn deadline(&self) -> Option<Instant> {
        self.started_at
            .map(|start| start + Duration::from_millis(self.current_limit_ms))
    }

    /// Returns the remaining duration at `now`, or `None` when no timer is armed.
    #[must_use]
    pub fn remaining_at(&self, now: Instant) -> Option<Duration> {
        let deadline = self.deadline()?;
        Some(deadline.saturating_duration_since(now))
    }

    /// Returns the remaining milliseconds at `now`, or `None` when no timer is armed.
    #[must_use]
    pub fn remaining_ms_at(&self, now: Instant) -> Option<u64> {
        self.remaining_at(now)
            .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
    }

    /// Returns the expired [`BatchWaitKind`] if the armed deadline has been reached at `now`.
    #[must_use]
    pub fn expired_kind_at(&self, now: Instant) -> Option<BatchWaitKind> {
        let kind = self.active_kind?;
        let deadline = self.deadline()?;
        if now >= deadline {
            Some(kind)
        } else {
            None
        }
    }

    /// Returns the expired [`BatchWaitKind`] against the current monotonic clock.
    #[must_use]
    pub fn expired_kind(&self) -> Option<BatchWaitKind> {
        self.expired_kind_at(Instant::now())
    }
}

/// Watch-channel state for awaiting `Sync2SessionRecord` from `batchType == 2`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionRecordWaitState {
    /// Metadata batch has not yet been decrypted.
    Pending,
    /// Session record decrypted and ready for `batchType == 1` message batches.
    Ready(Sync2SessionRecord),
    /// Session terminated before a valid session record was established.
    Failed(SyncFailureReason),
}

/// Summary of pure-`502` error receipts observed during a Sync V2 session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Empty502Evidence {
    /// True if the session produced any usable metadata, data batch, or imported message.
    pub has_usable_data: bool,
    /// True if any `SyncV2Error` carried an error code other than `502`.
    pub saw_non_502_error: bool,
    /// True if an unindexed (`idx == None`) final (`is_last == true`) `502` arrived.
    pub unindexed_final_502: bool,
    /// Distinct explicit batch indices that reported `err == 502`.
    pub indexed_502_ids: HashSet<u32>,
    /// Expected total batches (`last_idx + 1`) once `is_last == true` was observed.
    pub total_batches: Option<u32>,
}

/// Per-`sync_id` Sync V2 session state machine.
///
/// Owns the ephemeral [`SyncCurveKeyPair`], optional [`Sync2SessionRecord`], deduplicated
/// batch index tracker, bounded ordered preflight queue, [`BatchWaitTimer`], and `watch`
/// broadcast channels. Dropping or releasing this struct drops and zeroizes all key material.
pub struct SyncV2SessionState {
    sync_id: String,
    ephemeral_keypair: SyncCurveKeyPair,
    session_record: Option<Sync2SessionRecord>,
    step: SyncSessionStep,
    failure_reason: Option<SyncFailureReason>,
    mobile_idle: bool,
    responsed_batch_ids: HashSet<u32>,
    total_batches: Option<u32>,
    imported_messages: usize,
    pending_batches: BTreeMap<u32, PendingSyncBatch>,
    last_dispatched_idx: Option<u32>,
    options: SyncSessionOptions,
    batch_timer: BatchWaitTimer,
    /// Grace window after `isLast == true` before completing when Zalo Mobile skips empty batch indices.
    last_activity_at: Option<Instant>,
    /// Seen batch URLs for unindexed (`idx == None`) receipts so they never collide with explicit indices.
    seen_unindexed_urls: HashSet<String>,
    /// Synthetic descending index allocator for unindexed (`idx == None`) batches.
    next_unindexed_idx: u32,
    /// Number of real data/metadata batches accepted for this session (preserved after `mark_batch_consumed`).
    accepted_data_batches: u32,
    /// Most recent per-batch error code observed for error-only grace expiry reporting.
    last_error_code: Option<i32>,
    /// WebSocket connection identifier bound to this session once `cmd 590` is ACKed.
    ws_conn_id: Option<u64>,
    /// Distinct explicit batch indices that reported `err == 502`.
    indexed_502_ids: HashSet<u32>,
    /// True if any `SyncV2Error` carried a non-`502` error code.
    saw_non_502_error: bool,
    /// True if an unindexed (`idx == None`) final (`is_last == true`) `502` arrived.
    unindexed_final_502: bool,
    progress_tx: watch::Sender<SyncProgressSnapshot>,
    session_record_tx: watch::Sender<SessionRecordWaitState>,
}

impl SyncV2SessionState {
    /// Creates a new Sync V2 session state in [`SyncSessionStep::Idle`].
    #[must_use]
    pub fn new(
        sync_id: String,
        ephemeral_keypair: SyncCurveKeyPair,
        options: SyncSessionOptions,
    ) -> Self {
        let initial_snapshot = SyncProgressSnapshot {
            sync_id: sync_id.clone(),
            step: SyncSessionStep::Idle,
            received_batches: 0,
            total_batches: None,
            imported_messages: 0,
            mobile_idle: false,
            failure_reason: None,
        };
        let (progress_tx, _progress_rx) = watch::channel(initial_snapshot);
        let (session_record_tx, _record_rx) = watch::channel(SessionRecordWaitState::Pending);
        let batch_timer = BatchWaitTimer::new(
            options.batch_timeout_ms,
            options.keep_batch_wait_across_idle,
        );

        Self {
            sync_id,
            ephemeral_keypair,
            session_record: None,
            step: SyncSessionStep::Idle,
            failure_reason: None,
            mobile_idle: false,
            responsed_batch_ids: HashSet::new(),
            total_batches: None,
            imported_messages: 0,
            pending_batches: BTreeMap::new(),
            last_dispatched_idx: None,
            options,
            batch_timer,
            last_activity_at: None,
            seen_unindexed_urls: HashSet::new(),
            next_unindexed_idx: u32::MAX,
            accepted_data_batches: 0,
            last_error_code: None,
            ws_conn_id: None,
            indexed_502_ids: HashSet::new(),
            saw_non_502_error: false,
            unindexed_final_502: false,
            progress_tx,
            session_record_tx,
        }
    }

    /// Returns this session's `sync_id`.
    #[must_use]
    pub fn sync_id(&self) -> &str {
        &self.sync_id
    }

    /// Returns the ephemeral Curve25519 keypair generated for this session.
    #[must_use]
    pub fn ephemeral_keypair(&self) -> &SyncCurveKeyPair {
        &self.ephemeral_keypair
    }

    /// Returns the decrypted [`Sync2SessionRecord`] once `batchType == 2` is processed.
    #[must_use]
    pub fn session_record(&self) -> Option<&Sync2SessionRecord> {
        self.session_record.as_ref()
    }

    /// Returns the current [`SyncSessionStep`].
    #[must_use]
    pub fn step(&self) -> &SyncSessionStep {
        &self.step
    }

    /// Returns the recorded [`SyncFailureReason`], if any.
    #[must_use]
    pub fn failure_reason(&self) -> Option<&SyncFailureReason> {
        self.failure_reason.as_ref()
    }

    /// Returns the most recent per-batch error code observed for this session, if any.
    #[must_use]
    pub fn last_error_code(&self) -> Option<i32> {
        self.last_error_code
    }

    /// Returns the WebSocket connection identifier bound to this session, if any.
    #[must_use]
    pub fn ws_conn_id(&self) -> Option<u64> {
        self.ws_conn_id
    }

    /// Binds this session to active WebSocket connection `conn_id` unless already released.
    pub fn set_ws_conn_id(&mut self, conn_id: u64) {
        if !self.step.already_released() {
            self.ws_conn_id = Some(conn_id);
        }
    }

    /// Returns a snapshot of `502` empty-partition evidence observed during this session.
    #[must_use]
    pub fn empty_502_evidence(&self) -> Empty502Evidence {
        Empty502Evidence {
            has_usable_data: self.session_record.is_some()
                || self.accepted_data_batches > 0
                || self.imported_messages > 0,
            saw_non_502_error: self.saw_non_502_error,
            unindexed_final_502: self.unindexed_final_502,
            indexed_502_ids: self.indexed_502_ids.clone(),
            total_batches: self.total_batches,
        }
    }

    /// Returns whether mobile is currently in `Idle` state.
    #[must_use]
    pub fn mobile_idle(&self) -> bool {
        self.mobile_idle
    }

    /// Returns the set of distinct batch indices received so far.
    #[must_use]
    pub fn responsed_batch_ids(&self) -> &HashSet<u32> {
        &self.responsed_batch_ids
    }

    /// Returns the expected total batch count (`last_idx + 1`) once `is_last` is observed.
    #[must_use]
    pub fn total_batches(&self) -> Option<u32> {
        self.total_batches
    }

    /// Returns the cumulative imported message count for this session.
    #[must_use]
    pub fn imported_messages(&self) -> usize {
        self.imported_messages
    }

    /// Returns the number of batches currently buffered in `pending_batches`.
    #[must_use]
    pub fn pending_batches_len(&self) -> usize {
        self.pending_batches.len()
    }

    /// Returns the configured [`SyncSessionOptions`].
    #[must_use]
    pub fn options(&self) -> SyncSessionOptions {
        self.options
    }

    /// Returns a read-only reference to the session's [`BatchWaitTimer`].
    #[must_use]
    pub fn batch_timer(&self) -> &BatchWaitTimer {
        &self.batch_timer
    }

    /// Returns a mutable reference to the session's [`BatchWaitTimer`].
    pub fn batch_timer_mut(&mut self) -> &mut BatchWaitTimer {
        &mut self.batch_timer
    }

    /// Returns `true` when `total_batches == Some(n)` and `responsed_batch_ids.len() >= n`.
    #[must_use]
    pub fn is_fulfilled(&self) -> bool {
        matches!(
            self.total_batches,
            Some(total) if self.responsed_batch_ids.len() >= total as usize
        )
    }

    /// Returns `true` if this session has already passed mobile confirmation.
    #[must_use]
    pub fn already_confirmed(&self) -> bool {
        self.step.already_confirmed()
    }

    /// Builds a [`SyncProgressSnapshot`] reflecting the current state.
    #[must_use]
    pub fn snapshot(&self) -> SyncProgressSnapshot {
        SyncProgressSnapshot {
            sync_id: self.sync_id.clone(),
            step: self.step.clone(),
            received_batches: self.responsed_batch_ids.len().min(u32::MAX as usize) as u32,
            total_batches: self.total_batches,
            imported_messages: self.imported_messages,
            mobile_idle: self.mobile_idle,
            failure_reason: self.failure_reason.clone(),
        }
    }

    /// Subscribes to live [`SyncProgressSnapshot`] updates via `tokio::sync::watch`.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<SyncProgressSnapshot> {
        self.progress_tx.subscribe()
    }

    /// Subscribes to [`SessionRecordWaitState`] updates for awaiting `batchType == 2`.
    #[must_use]
    pub fn subscribe_session_record(&self) -> watch::Receiver<SessionRecordWaitState> {
        self.session_record_tx.subscribe()
    }

    /// Transitions from `Idle` to `Requested` at `now` and arms the initial connect or batch timer.
    ///
    /// Preserves any already-armed timer if a control event (such as `UserConfirmed` or a batch)
    /// advanced the session before the `cmd 590` ACK arrived.
    pub fn mark_requested_at(&mut self, now: Instant) {
        if !matches!(self.step, SyncSessionStep::Idle) {
            return;
        }
        self.step = SyncSessionStep::Requested;
        if self.batch_timer.active_kind().is_none() {
            if self.options.connect_timeout_ms > 0 {
                self.batch_timer
                    .start_at(BatchWaitKind::Connect, self.options.connect_timeout_ms, now);
            } else {
                self.batch_timer
                    .start_at(BatchWaitKind::Batch, self.options.batch_timeout_ms, now);
            }
        }
        self.broadcast_snapshot();
    }

    /// Transitions from `Idle` to `Requested` using the current monotonic clock.
    pub fn mark_requested(&mut self) {
        self.mark_requested_at(Instant::now());
    }

    /// Arms the wakeup timer (`SYNC_WAKEUP_TIMEOUT_MS`) at `now` after sending `cmd 592`.
    pub fn mark_wakeup_sent_at(&mut self, now: Instant) {
        if self.step.is_terminal() {
            return;
        }
        self.batch_timer
            .arm_at(BatchWaitKind::Wakeup, self.options.wakeup_timeout_ms, now);
        self.broadcast_snapshot();
    }

    /// Arms the wakeup timer using the current monotonic clock.
    pub fn mark_wakeup_sent(&mut self) {
        self.mark_wakeup_sent_at(Instant::now());
    }

    /// Stores the decrypted [`Sync2SessionRecord`], refreshes activity at `now`, and wakes awaiting `batchType == 1` tasks.
    pub fn set_session_record_at(&mut self, record: Sync2SessionRecord, now: Instant) {
        if self.step.already_released() {
            return;
        }
        self.last_activity_at = Some(now);
        self.session_record = Some(record.clone());
        self.session_record_tx
            .send_replace(SessionRecordWaitState::Ready(record));
    }

    /// Stores the decrypted [`Sync2SessionRecord`] and wakes all awaiting `batchType == 1` tasks.
    pub fn set_session_record(&mut self, record: Sync2SessionRecord) {
        self.set_session_record_at(record, Instant::now());
    }

    /// Records a session-record failure and transitions the session to `Failed(reason)`.
    ///
    /// Overrides `Fulfilled` when no session record was ever established (for example, a single
    /// `batchType == 2` notification with `isLast == true` whose metadata decryption failed).
    pub fn fail_session_record(&mut self, reason: SyncFailureReason) {
        self.session_record_tx
            .send_replace(SessionRecordWaitState::Failed(reason.clone()));
        if self.session_record.is_none() && self.step == SyncSessionStep::Fulfilled {
            self.step = SyncSessionStep::Failed(reason.clone());
            self.failure_reason = Some(reason);
            self.mobile_idle = false;
            self.batch_timer.clear();
            self.broadcast_snapshot();
            return;
        }
        self.mark_failed(reason);
    }

    /// Removes a batch from `pending_batches` once the worker has accepted it for import,
    /// keeping `MAX_PENDING_BATCHES` scoped to unconsumed work.
    pub fn mark_batch_consumed(&mut self, url: &str) {
        self.pending_batches.retain(|_, batch| batch.url != url);
    }

    /// Marks the session as failed when an accepted message batch exhausts retries or fails decryption,
    /// overriding `Fulfilled` while preserving other terminal states (`FallbackV1`, `Cancelled`, `Rejected`, `Released`).
    pub fn record_batch_import_failure(&mut self, reason: SyncFailureReason) {
        if self.step.is_terminal() && self.step != SyncSessionStep::Fulfilled {
            return;
        }
        self.step = SyncSessionStep::Failed(reason.clone());
        self.failure_reason = Some(reason);
        self.mobile_idle = false;
        self.batch_timer.clear();
        self.broadcast_snapshot();
    }

    /// Increments the imported message counter, refreshes activity at `now`, and broadcasts an updated snapshot.
    pub fn record_imported_messages_at(&mut self, added: usize, now: Instant) {
        self.last_activity_at = Some(now);
        self.imported_messages = self.imported_messages.saturating_add(added);
        self.broadcast_snapshot();
    }

    /// Increments the imported message counter and broadcasts an updated snapshot.
    pub fn record_imported_messages(&mut self, added: usize) {
        self.record_imported_messages_at(added, Instant::now());
    }

    /// Transitions the session to `FallbackV1` with an optional diagnostic reason.
    pub fn mark_fallback_v1(&mut self, reason: Option<SyncFailureReason>) {
        if self.step.is_terminal() {
            return;
        }
        self.step = SyncSessionStep::FallbackV1;
        self.failure_reason = reason.clone();
        self.mobile_idle = false;
        self.batch_timer.clear();
        self.notify_session_record_failed(
            reason.unwrap_or(SyncFailureReason::ProtocolError(SYNC_V2_FALLBACK_ERR_211)),
        );
        self.broadcast_snapshot();
    }

    /// Transitions the session to `Failed(reason)` if not already terminal.
    pub fn mark_failed(&mut self, reason: SyncFailureReason) {
        if self.step.is_terminal() {
            return;
        }
        self.step = SyncSessionStep::Failed(reason.clone());
        self.failure_reason = Some(reason.clone());
        self.mobile_idle = false;
        self.batch_timer.clear();
        self.notify_session_record_failed(reason);
        self.broadcast_snapshot();
    }

    /// Transitions the session to `Cancelled` if not already terminal.
    pub fn mark_cancelled(&mut self) {
        if self.step.is_terminal() {
            return;
        }
        self.step = SyncSessionStep::Cancelled;
        self.failure_reason = Some(SyncFailureReason::UserCancelled);
        self.mobile_idle = false;
        self.batch_timer.clear();
        self.notify_session_record_failed(SyncFailureReason::UserCancelled);
        self.broadcast_snapshot();
    }

    /// Releases the session, clearing and zeroizing stored session records and pending buffers.
    pub fn release(&mut self) {
        if self.step.already_released() {
            return;
        }
        self.session_record = None;
        self.pending_batches.clear();
        self.responsed_batch_ids.clear();
        self.indexed_502_ids.clear();
        self.batch_timer.clear();
        self.mobile_idle = false;
        self.step = SyncSessionStep::Released;
        self.session_record_tx
            .send_replace(SessionRecordWaitState::Failed(
                SyncFailureReason::UserCancelled,
            ));
        self.broadcast_snapshot();
    }

    /// Checks whether the armed timer has expired at `now`, transitioning to `Failed` if so.
    ///
    /// When `isLast == true` has already arrived (`total_batches.is_some()`) and Zalo Mobile
    /// skipped empty batch indices, transitions cleanly to [`SyncSessionStep::Fulfilled`] after
    /// a 3-second quiet grace window instead of stalling until the 30-second batch timeout.
    pub fn check_timeout_at(&mut self, now: Instant) -> Option<SyncFailureReason> {
        if self.step.is_terminal() {
            return None;
        }
        if self.step == SyncSessionStep::ReceivingBackup
            && !self.mobile_idle
            && !self.responsed_batch_ids.is_empty()
        {
            let has_usable_data = self.session_record.is_some()
                || self.accepted_data_batches > 0
                || self.imported_messages > 0;
            let quiet_grace_ms = if self.total_batches.is_some() {
                if has_usable_data {
                    Some(3_000)
                } else {
                    Some(8_000)
                }
            } else if self.session_record.is_some() {
                Some(6_000)
            } else {
                None
            };
            if let Some(grace_ms) = quiet_grace_ms {
                if self.last_activity_at.is_some_and(|t| {
                    now.saturating_duration_since(t) >= Duration::from_millis(grace_ms)
                }) {
                    if !has_usable_data {
                        if let Some(code) = self.last_error_code {
                            let reason = SyncFailureReason::ProtocolError(code);
                            self.mark_failed(reason.clone());
                            return Some(reason);
                        }
                    }
                    self.step = SyncSessionStep::Fulfilled;
                    self.batch_timer.clear();
                    self.broadcast_snapshot();
                    return None;
                }
            }
        }
        let kind = self.batch_timer.expired_kind_at(now)?;
        let reason = kind.failure_reason();
        self.mark_failed(reason.clone());
        Some(reason)
    }

    /// Checks whether the armed timer has expired against the current monotonic clock.
    pub fn check_timeout(&mut self) -> Option<SyncFailureReason> {
        self.check_timeout_at(Instant::now())
    }

    /// Drains ready batches from `pending_batches` in preflight order.
    ///
    /// Metadata batches (`batchType == 2`) are always drained first so the session record
    /// can be established before message decryption. Message batches (`batchType == 1`) are
    /// drained in ascending `idx` order while consecutive (`idx - prev <= 1`).
    pub fn drain_ready_batches(&mut self) -> Vec<PendingSyncBatch> {
        let mut ready = Vec::new();
        let meta_keys: Vec<u32> = self
            .pending_batches
            .iter()
            .filter_map(|(idx, batch)| {
                (batch.batch_type == BATCH_TYPE_METADATA_EMBEDDED).then_some(*idx)
            })
            .collect();
        for idx in meta_keys {
            if let Some(batch) = self.pending_batches.remove(&idx) {
                ready.push(batch);
            }
        }

        let candidate_keys: Vec<u32> = self.pending_batches.keys().copied().collect();
        for idx in candidate_keys {
            let prev = self.last_dispatched_idx.unwrap_or(0);
            if idx.saturating_sub(prev) <= 1 {
                if let Some(batch) = self.pending_batches.remove(&idx) {
                    self.last_dispatched_idx = Some(
                        self.last_dispatched_idx
                            .map_or(idx, |existing| existing.max(idx)),
                    );
                    ready.push(batch);
                }
            }
        }
        ready
    }

    /// Applies a [`SyncControlEventV2`] at `now`, returning `true` if the event matched this session.
    pub fn apply_control_event_at(&mut self, event: &SyncControlEventV2, now: Instant) -> bool {
        if self.step.is_terminal() {
            return false;
        }
        match event {
            SyncControlEventV2::WaitingConfirmOnPhone { sync_id } => {
                if sync_id != &self.sync_id {
                    return false;
                }
                self.step = SyncSessionStep::WaitingConfirm;
                self.mobile_idle = false;
                let timeout = if self.options.connect_timeout_ms > 0 {
                    self.options.connect_timeout_ms
                } else {
                    self.options.batch_timeout_ms
                };
                self.batch_timer
                    .start_at(BatchWaitKind::Connect, timeout, now);
                self.broadcast_snapshot();
                true
            }
            SyncControlEventV2::UserConfirmed { sync_id, .. } => {
                if let Some(id) = sync_id {
                    if !id.is_empty() && id != &self.sync_id {
                        return false;
                    }
                }
                if matches!(
                    self.step,
                    SyncSessionStep::Idle
                        | SyncSessionStep::Requested
                        | SyncSessionStep::WaitingConfirm
                ) {
                    self.step = SyncSessionStep::Preparing;
                }
                self.mobile_idle = false;
                self.batch_timer
                    .start_at(BatchWaitKind::Batch, self.options.batch_timeout_ms, now);
                self.broadcast_snapshot();
                true
            }
            SyncControlEventV2::SyncV2MobileIdle { sync_id } => {
                if sync_id != &self.sync_id {
                    return false;
                }
                self.mobile_idle = true;
                if !self.batch_timer.pause_at(now) {
                    self.batch_timer.clear();
                }
                self.broadcast_snapshot();
                true
            }
            SyncControlEventV2::SyncV2MobileActive { sync_id } => {
                if sync_id != &self.sync_id {
                    return false;
                }
                self.mobile_idle = false;
                self.last_activity_at = Some(now);
                if self.batch_timer.resume_at(now).is_none() {
                    self.batch_timer.start_at(
                        BatchWaitKind::Batch,
                        self.options.batch_timeout_ms,
                        now,
                    );
                }
                self.broadcast_snapshot();
                true
            }
            SyncControlEventV2::UserRejected { sync_id } => {
                if let Some(id) = sync_id {
                    if !id.is_empty() && id != &self.sync_id {
                        return false;
                    }
                }
                self.step = SyncSessionStep::Rejected;
                self.failure_reason = Some(SyncFailureReason::UserRejected);
                self.mobile_idle = false;
                self.batch_timer.clear();
                self.notify_session_record_failed(SyncFailureReason::UserRejected);
                self.broadcast_snapshot();
                true
            }
            SyncControlEventV2::UserCancelled { sync_id } => {
                if let Some(id) = sync_id {
                    if !id.is_empty() && id != &self.sync_id {
                        return false;
                    }
                }
                self.mark_cancelled();
                true
            }
            SyncControlEventV2::MobileBusyRestoring { sync_id } => {
                if let Some(id) = sync_id {
                    if !id.is_empty() && id != &self.sync_id {
                        return false;
                    }
                }
                self.mark_failed(SyncFailureReason::MobileBusy);
                true
            }
            SyncControlEventV2::MobileLowStorage { sync_id } => {
                if sync_id != &self.sync_id {
                    return false;
                }
                self.mark_failed(SyncFailureReason::MobileLowStorage);
                true
            }
            SyncControlEventV2::MobileLogout { sync_id } => {
                if sync_id != &self.sync_id {
                    return false;
                }
                self.mark_failed(SyncFailureReason::MobileLogout);
                true
            }
            SyncControlEventV2::SyncV2Batch {
                url,
                sync_id,
                batch_type,
                idx,
                is_last,
            } => {
                if sync_id != &self.sync_id {
                    return false;
                }
                if !matches!(*batch_type, BATCH_TYPE_METADATA_EMBEDDED | BATCH_TYPE_MESSAGE) {
                    return true;
                }
                self.mobile_idle = false;
                let batch_idx = match idx {
                    Some(explicit) => {
                        if self.responsed_batch_ids.contains(explicit) {
                            return true;
                        }
                        *explicit
                    }
                    None => {
                        if !self.seen_unindexed_urls.insert(url.clone()) {
                            if *is_last {
                                self.last_activity_at = Some(now);
                                let candidate =
                                    self.responsed_batch_ids.len().min(u32::MAX as usize) as u32;
                                self.total_batches = Some(
                                    self.total_batches
                                        .map_or(candidate, |existing| existing.max(candidate)),
                                );
                                if self.is_fulfilled() {
                                    self.step = SyncSessionStep::Fulfilled;
                                    self.batch_timer.clear();
                                }
                                self.broadcast_snapshot();
                            }
                            return true;
                        }
                        let synthetic = self.next_unindexed_idx;
                        self.next_unindexed_idx = self.next_unindexed_idx.saturating_sub(1);
                        synthetic
                    }
                };
                if self.pending_batches.len() >= MAX_PENDING_BATCHES {
                    self.mark_failed(SyncFailureReason::ProtocolError(-1));
                    return true;
                }
                self.responsed_batch_ids.insert(batch_idx);
                if matches!(*batch_type, BATCH_TYPE_METADATA_EMBEDDED | BATCH_TYPE_MESSAGE) {
                    self.accepted_data_batches = self.accepted_data_batches.saturating_add(1);
                }
                self.last_activity_at = Some(now);
                self.pending_batches.insert(
                    batch_idx,
                    PendingSyncBatch {
                        sync_id: sync_id.clone(),
                        url: url.clone(),
                        batch_type: *batch_type,
                        idx: batch_idx,
                        is_last: *is_last,
                    },
                );
                if *is_last {
                    let candidate = match idx {
                        Some(explicit) => explicit.saturating_add(1),
                        None => self.responsed_batch_ids.len().min(u32::MAX as usize) as u32,
                    };
                    self.total_batches = Some(match idx {
                        Some(_) => candidate,
                        None => self
                            .total_batches
                            .map_or(candidate, |existing| existing.max(candidate)),
                    });
                }
                if self.is_fulfilled() {
                    self.step = SyncSessionStep::Fulfilled;
                    self.batch_timer.clear();
                } else {
                    self.step = SyncSessionStep::ReceivingBackup;
                    self.batch_timer.start_at(
                        BatchWaitKind::Batch,
                        self.options.batch_timeout_ms,
                        now,
                    );
                }
                self.broadcast_snapshot();
                true
            }
            SyncControlEventV2::SyncV2EmptyDone { sync_id, idx } => {
                if sync_id != &self.sync_id {
                    return false;
                }
                self.mobile_idle = false;
                self.last_activity_at = Some(now);
                if let Some(batch_idx) = idx {
                    self.responsed_batch_ids.insert(*batch_idx);
                    self.total_batches = Some(batch_idx.saturating_add(1));
                } else {
                    self.total_batches =
                        Some(self.responsed_batch_ids.len().min(u32::MAX as usize) as u32);
                }
                if self.is_fulfilled() || idx.is_none() {
                    self.step = SyncSessionStep::Fulfilled;
                    self.batch_timer.clear();
                } else {
                    self.step = SyncSessionStep::ReceivingBackup;
                    self.batch_timer.start_at(
                        BatchWaitKind::Batch,
                        self.options.batch_timeout_ms,
                        now,
                    );
                }
                self.broadcast_snapshot();
                true
            }
            SyncControlEventV2::SyncV2Error {
                sync_id,
                idx,
                err,
                is_last,
                ..
            } => {
                if sync_id != &self.sync_id {
                    return false;
                }
                let code = (*err).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
                if code == SYNC_V2_FALLBACK_ERR_211 || code == SYNC_V2_FALLBACK_ERR_1034 {
                    self.mark_fallback_v1(Some(SyncFailureReason::ProtocolError(code)));
                    return true;
                }
                if code != 502 {
                    self.saw_non_502_error = true;
                }
                if let Some(batch_idx) = idx {
                    if self.responsed_batch_ids.contains(batch_idx)
                        && (!*is_last || self.total_batches.is_some())
                    {
                        return true;
                    }
                }
                self.mobile_idle = false;
                self.last_activity_at = Some(now);
                self.last_error_code = Some(code);
                if code == 502 {
                    if let Some(batch_idx) = idx {
                        self.indexed_502_ids.insert(*batch_idx);
                    } else if *is_last {
                        self.unindexed_final_502 = true;
                    }
                }
                if let Some(batch_idx) = idx {
                    self.responsed_batch_ids.insert(*batch_idx);
                    if *is_last {
                        self.total_batches = Some(batch_idx.saturating_add(1));
                    }
                } else if *is_last {
                    self.total_batches =
                        Some(self.responsed_batch_ids.len().min(u32::MAX as usize) as u32);
                }
                let has_usable_data = self.imported_messages > 0
                    || self.session_record.is_some()
                    || self.accepted_data_batches > 0;
                if self.is_fulfilled() && has_usable_data {
                    self.step = SyncSessionStep::Fulfilled;
                    self.batch_timer.clear();
                    self.broadcast_snapshot();
                } else if !*is_last || idx.is_some() {
                    self.step = SyncSessionStep::ReceivingBackup;
                    self.batch_timer.start_at(
                        BatchWaitKind::Batch,
                        self.options.batch_timeout_ms,
                        now,
                    );
                    self.broadcast_snapshot();
                } else if has_usable_data {
                    self.step = SyncSessionStep::Fulfilled;
                    self.batch_timer.clear();
                    self.broadcast_snapshot();
                } else {
                    self.mark_failed(SyncFailureReason::ProtocolError(code));
                }
                true
            }
            SyncControlEventV2::TransferAfterLogin { .. }
            | SyncControlEventV2::BackupReady { .. }
            | SyncControlEventV2::SyncV1Status { .. } => false,
        }
    }

    /// Applies a [`SyncControlEventV2`] using the current monotonic clock.
    pub fn apply_control_event(&mut self, event: &SyncControlEventV2) -> bool {
        self.apply_control_event_at(event, Instant::now())
    }

    fn broadcast_snapshot(&self) {
        let _ = self.progress_tx.send(self.snapshot());
    }

    fn notify_session_record_failed(&self, reason: SyncFailureReason) {
        if matches!(
            *self.session_record_tx.borrow(),
            SessionRecordWaitState::Pending
        ) {
            self.session_record_tx
                .send_replace(SessionRecordWaitState::Failed(reason));
        }
    }
}

#[derive(Default)]
struct RegistryInner {
    sessions: HashMap<String, SyncV2SessionState>,
    active_sync_id: Option<String>,
    any_confirmed_in_user_session: bool,
}

/// Thread-safe, `sync_id`-keyed registry of active [`SyncV2SessionState`] instances.
///
/// Uses short, non-blocking `std::sync::Mutex` critical sections so no `MutexGuard`
/// is ever held across `.await`.
#[derive(Default)]
pub struct SyncSessionRegistry {
    inner: Mutex<RegistryInner>,
}

impl SyncSessionRegistry {
    /// Creates an empty session registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a process-wide [`SyncSessionRegistry`] singleton for worker/orchestrator wiring.
    #[must_use]
    pub fn global() -> &'static Self {
        static GLOBAL: OnceLock<SyncSessionRegistry> = OnceLock::new();
        GLOBAL.get_or_init(SyncSessionRegistry::new)
    }

    /// Computes effective [`SyncSessionOptions`] for a new session, setting
    /// `connect_timeout_ms = 0` once any session in this user sync session has confirmed.
    #[must_use]
    pub fn effective_options(&self, base: SyncSessionOptions) -> SyncSessionOptions {
        let guard = self.lock_inner();
        if guard.any_confirmed_in_user_session {
            base.for_subsequent_session()
        } else {
            base
        }
    }

    /// Registers a new [`SyncV2SessionState`] keyed by `sync_id` and returns its progress watcher.
    pub fn register_session(
        &self,
        sync_id: String,
        ephemeral_keypair: SyncCurveKeyPair,
        base_options: SyncSessionOptions,
    ) -> watch::Receiver<SyncProgressSnapshot> {
        let mut guard = self.lock_inner();
        let options = if guard.any_confirmed_in_user_session {
            base_options.for_subsequent_session()
        } else {
            base_options
        };
        let state = SyncV2SessionState::new(sync_id.clone(), ephemeral_keypair, options);
        let rx = state.subscribe();
        guard.active_sync_id = Some(sync_id.clone());
        guard.sessions.insert(sync_id, state);
        rx
    }

    /// Executes a synchronous closure against a specific session by `sync_id`.
    pub fn with_session<R>(
        &self,
        sync_id: &str,
        f: impl FnOnce(&SyncV2SessionState) -> R,
    ) -> Option<R> {
        let guard = self.lock_inner();
        guard.sessions.get(sync_id).map(f)
    }

    /// Executes a synchronous mutating closure against a specific session by `sync_id`.
    pub fn with_session_mut<R>(
        &self,
        sync_id: &str,
        f: impl FnOnce(&mut SyncV2SessionState) -> R,
    ) -> Option<R> {
        let mut guard = self.lock_inner();
        let confirmed_before = guard
            .sessions
            .get(sync_id)
            .is_some_and(SyncV2SessionState::already_confirmed);
        let out = guard.sessions.get_mut(sync_id).map(f);
        if !confirmed_before
            && guard
                .sessions
                .get(sync_id)
                .is_some_and(SyncV2SessionState::already_confirmed)
        {
            guard.any_confirmed_in_user_session = true;
        }
        out
    }

    /// Returns the currently active `sync_id`, if any.
    #[must_use]
    pub fn active_sync_id(&self) -> Option<String> {
        self.lock_inner().active_sync_id.clone()
    }

    /// Returns the number of tracked sessions in the registry.
    #[must_use]
    pub fn session_count(&self) -> usize {
        self.lock_inner().sessions.len()
    }

    /// Returns whether any session in the current user sync session has confirmed.
    #[must_use]
    pub fn any_confirmed_in_user_session(&self) -> bool {
        self.lock_inner().any_confirmed_in_user_session
    }

    /// Returns a progress snapshot for `sync_id`, if present.
    #[must_use]
    pub fn snapshot(&self, sync_id: &str) -> Option<SyncProgressSnapshot> {
        self.with_session(sync_id, SyncV2SessionState::snapshot)
    }

    /// Subscribes to progress updates for `sync_id`, if present.
    #[must_use]
    pub fn subscribe(&self, sync_id: &str) -> Option<watch::Receiver<SyncProgressSnapshot>> {
        self.with_session(sync_id, SyncV2SessionState::subscribe)
    }

    /// Routes a [`SyncControlEventV2`] to matching session(s) at `now`, returning updated count.
    pub fn apply_control_event_at(&self, event: &SyncControlEventV2, now: Instant) -> usize {
        let mut guard = self.lock_inner();
        let mut updated = 0_usize;
        let mut newly_confirmed = false;

        match event_target_sync_id(event) {
            EventTarget::Specific(target_id) => {
                if let Some(session) = guard.sessions.get_mut(target_id) {
                    if session.apply_control_event_at(event, now) {
                        updated += 1;
                        if session.already_confirmed() {
                            newly_confirmed = true;
                        }
                    }
                }
            }
            EventTarget::BroadcastActive => {
                for session in guard.sessions.values_mut() {
                    if !session.step().is_terminal() && session.apply_control_event_at(event, now) {
                        updated += 1;
                        if session.already_confirmed() {
                            newly_confirmed = true;
                        }
                    }
                }
            }
            EventTarget::Ignored => {}
        }

        if newly_confirmed {
            guard.any_confirmed_in_user_session = true;
        }
        updated
    }

    /// Routes a [`SyncControlEventV2`] using the current monotonic clock.
    pub fn apply_control_event(&self, event: &SyncControlEventV2) -> usize {
        self.apply_control_event_at(event, Instant::now())
    }

    /// Evaluates armed timeouts across all non-terminal sessions at `now`.
    pub fn check_timeouts_at(&self, now: Instant) -> Vec<(String, SyncFailureReason)> {
        let mut guard = self.lock_inner();
        let mut expired = Vec::new();
        for (sync_id, session) in &mut guard.sessions {
            if let Some(reason) = session.check_timeout_at(now) {
                expired.push((sync_id.clone(), reason));
            }
        }
        expired
    }

    /// Evaluates armed timeouts across all non-terminal sessions using the current monotonic clock.
    pub fn check_timeouts(&self) -> Vec<(String, SyncFailureReason)> {
        self.check_timeouts_at(Instant::now())
    }

    /// Awaits a [`Sync2SessionRecord`] for `sync_id` up to `session_record_timeout_ms`
    /// without holding any mutex guard across `.await`.
    ///
    /// # Errors
    /// Returns [`SyncFailureReason::SessionRecordTimeout`] if the deadline expires,
    /// [`SyncFailureReason::UserCancelled`] if the session was removed/released, or
    /// the session's recorded failure reason if it failed before receiving metadata.
    pub async fn wait_for_session_record(
        &self,
        sync_id: &str,
    ) -> Result<Sync2SessionRecord, SyncFailureReason> {
        let (mut rx, timeout_ms) = {
            let guard = self.lock_inner();
            let Some(session) = guard.sessions.get(sync_id) else {
                return Err(SyncFailureReason::UserCancelled);
            };
            if let Some(record) = session.session_record() {
                return Ok(record.clone());
            }
            (
                session.subscribe_session_record(),
                session.options().session_record_timeout_ms,
            )
        };

        let wait_fut = async move {
            loop {
                {
                    let state = rx.borrow();
                    match &*state {
                        SessionRecordWaitState::Ready(record) => return Ok(record.clone()),
                        SessionRecordWaitState::Failed(reason) => return Err(reason.clone()),
                        SessionRecordWaitState::Pending => {}
                    }
                }
                if rx.changed().await.is_err() {
                    return Err(SyncFailureReason::UserCancelled);
                }
            }
        };

        match tokio::time::timeout(Duration::from_millis(timeout_ms), wait_fut).await {
            Ok(res) => res,
            Err(_) => {
                let _ = self.with_session_mut(sync_id, |session| {
                    if session.session_record().is_none() {
                        session.fail_session_record(SyncFailureReason::SessionRecordTimeout);
                    }
                });
                Err(SyncFailureReason::SessionRecordTimeout)
            }
        }
    }

    /// Releases and removes a single session by `sync_id`, dropping and zeroizing its key material.
    pub fn remove_session(&self, sync_id: &str) -> bool {
        let mut guard = self.lock_inner();
        let removed = guard.sessions.remove(sync_id);
        if guard.active_sync_id.as_deref() == Some(sync_id) {
            guard.active_sync_id = None;
        }
        if let Some(mut session) = removed {
            session.release();
            drop(session);
            true
        } else {
            false
        }
    }

    /// Marks all non-terminal sessions failed with [`SyncFailureReason::SocketClosed`].
    pub fn fail_all_on_socket_closed(&self) {
        let mut guard = self.lock_inner();
        for session in guard.sessions.values_mut() {
            if !session.step().is_terminal() {
                session.mark_failed(SyncFailureReason::SocketClosed);
            }
        }
    }

    /// Marks all non-terminal sessions bound to WebSocket connection `conn_id` failed with
    /// [`SyncFailureReason::SocketClosed`], leaving sessions on other connections untouched.
    pub fn fail_sessions_for_conn_on_socket_closed(&self, conn_id: u64) -> usize {
        let mut guard = self.lock_inner();
        let mut failed = 0_usize;
        for session in guard.sessions.values_mut() {
            if session.ws_conn_id() == Some(conn_id) && !session.step().is_terminal() {
                session.mark_failed(SyncFailureReason::SocketClosed);
                failed += 1;
            }
        }
        failed
    }

    /// Clears all session records, drops/zeroizes all [`SyncCurveKeyPair`] and
    /// [`Sync2SessionRecord`] material, notifies watchers, and resets user-session confirmation state.
    pub fn reset_for_account_switch(&self) {
        let mut guard = self.lock_inner();
        let drained: Vec<SyncV2SessionState> =
            guard.sessions.drain().map(|(_, state)| state).collect();
        guard.active_sync_id = None;
        guard.any_confirmed_in_user_session = false;
        drop(guard);

        for mut session in drained {
            session.release();
            drop(session);
        }
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, RegistryInner> {
        self.inner.lock().unwrap_or_else(|err| err.into_inner())
    }
}

enum EventTarget<'a> {
    Specific(&'a str),
    BroadcastActive,
    Ignored,
}

fn event_target_sync_id(event: &SyncControlEventV2) -> EventTarget<'_> {
    match event {
        SyncControlEventV2::WaitingConfirmOnPhone { sync_id }
        | SyncControlEventV2::SyncV2MobileActive { sync_id }
        | SyncControlEventV2::SyncV2MobileIdle { sync_id }
        | SyncControlEventV2::MobileLowStorage { sync_id }
        | SyncControlEventV2::MobileLogout { sync_id }
        | SyncControlEventV2::SyncV2Batch { sync_id, .. }
        | SyncControlEventV2::SyncV2EmptyDone { sync_id, .. }
        | SyncControlEventV2::SyncV2Error { sync_id, .. } => EventTarget::Specific(sync_id),
        SyncControlEventV2::UserConfirmed { sync_id, .. }
        | SyncControlEventV2::UserRejected { sync_id }
        | SyncControlEventV2::UserCancelled { sync_id }
        | SyncControlEventV2::MobileBusyRestoring { sync_id } => match sync_id.as_deref() {
            Some(id) if !id.is_empty() => EventTarget::Specific(id),
            _ => EventTarget::BroadcastActive,
        },
        SyncControlEventV2::TransferAfterLogin { .. }
        | SyncControlEventV2::BackupReady { .. }
        | SyncControlEventV2::SyncV1Status { .. } => EventTarget::Ignored,
    }
}
