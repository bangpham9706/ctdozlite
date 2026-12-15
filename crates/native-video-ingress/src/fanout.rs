//! Bounded multi-consumer fanout for encoded call video access units.

use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

/// Largest encoded access unit the fanout accepts (1 MiB, matching ingress assembly).
pub const MAX_AU_BYTES: usize = 1024 * 1024;

/// One encoded access unit as produced by the media loop.
#[derive(Clone, Debug)]
pub struct VideoAu {
    /// Stable stream key such as `call_local_video` or `call_remote_video_2`.
    pub stream_key: String,
    /// Encoded Annex-B access unit. Shared so fanout copies stay cheap.
    pub data: Arc<Vec<u8>>,
    /// True when the unit carries an IDR the decoder can start from.
    pub keyframe: bool,
    /// Monotonic per-stream unit counter; a gap tells the consumer it lost units.
    pub seq: u32,
    /// RTP timestamp shared by the unit's packets.
    pub ts: u32,
}

struct Slot {
    queue: VecDeque<VideoAu>,
    /// Stream keys this consumer has seen a keyframe for: a late subscriber
    /// waits for an IDR per stream, and one stream's IDR never arms another.
    armed: HashSet<String>,
    /// Set when the receiver is dropped; the slot is reused by later subscribers.
    closed: bool,
}

struct Inner {
    capacity: usize,
    slots: Mutex<Vec<Slot>>,
    ready: Condvar,
    dropped: AtomicU64,
}

/// Producer side of a bounded fanout: never blocks, drops for slow consumers.
#[derive(Clone)]
pub struct VideoFanout {
    inner: Arc<Inner>,
}

impl VideoFanout {
    /// Creates a fanout holding at most `capacity` units per consumer.
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: Arc::new(Inner {
                capacity: capacity.max(1),
                slots: Mutex::new(Vec::new()),
                ready: Condvar::new(),
                dropped: AtomicU64::new(0),
            }),
        }
    }

    /// Registers a consumer. It receives nothing until the next keyframe.
    pub fn subscribe(&self) -> VideoFanoutRx {
        let mut slots = lock(&self.inner.slots);
        let slot = Slot {
            queue: VecDeque::new(),
            armed: HashSet::new(),
            closed: false,
        };
        let id = match slots.iter().position(|slot| slot.closed) {
            Some(id) => {
                slots[id] = slot;
                id
            }
            None => {
                slots.push(slot);
                slots.len() - 1
            }
        };
        VideoFanoutRx {
            inner: self.inner.clone(),
            id,
        }
    }

    /// Delivers one unit to every live consumer.
    ///
    /// An empty or oversize unit is rejected. Arming and overflow drops are
    /// per `stream_key`: a full queue loses only the overflowing stream's
    /// queued units and disarms only that stream, so a slow consumer costs
    /// itself frames of that stream, never the producer or its peers.
    pub fn publish(&self, au: VideoAu) {
        if au.data.is_empty() || au.data.len() > MAX_AU_BYTES {
            self.inner.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let mut dropped = 0u64;
        {
            let mut slots = lock(&self.inner.slots);
            for slot in slots.iter_mut().filter(|slot| !slot.closed) {
                if au.keyframe {
                    slot.armed.insert(au.stream_key.clone());
                }
                if !slot.armed.contains(&au.stream_key) {
                    dropped += 1;
                    continue;
                }
                if slot.queue.len() >= self.inner.capacity {
                    let queued_before = slot.queue.len();
                    slot.queue.retain(|queued| queued.stream_key != au.stream_key);
                    dropped += (queued_before - slot.queue.len()) as u64;
                    slot.armed.remove(&au.stream_key);
                    if au.keyframe {
                        slot.armed.insert(au.stream_key.clone());
                    } else {
                        dropped += 1;
                        continue;
                    }
                }
                slot.queue.push_back(au.clone());
            }
        }
        self.inner.dropped.fetch_add(dropped, Ordering::Relaxed);
        self.inner.ready.notify_all();
    }

    /// Units dropped so far: oversize units, pre-keyframe units and slow-consumer backlog.
    pub fn dropped(&self) -> u64 {
        self.inner.dropped.load(Ordering::Relaxed)
    }
}

/// Consumer side of a [`VideoFanout`].
pub struct VideoFanoutRx {
    inner: Arc<Inner>,
    id: usize,
}

impl VideoFanoutRx {
    /// Pops the next unit without blocking.
    pub fn try_recv(&self) -> Option<VideoAu> {
        lock(&self.inner.slots)
            .get_mut(self.id)
            .filter(|slot| !slot.closed)
            .and_then(|slot| slot.queue.pop_front())
    }

    /// Waits at most `timeout` for the next unit.
    pub fn recv_timeout(&self, timeout: Duration) -> Option<VideoAu> {
        let deadline = std::time::Instant::now() + timeout;
        let mut waited = lock(&self.inner.slots);
        loop {
            {
                let slot = waited.get_mut(self.id)?;
                if slot.closed {
                    return None;
                }
                if let Some(au) = slot.queue.pop_front() {
                    return Some(au);
                }
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let (next, outcome) = match self
                .inner
                .ready
                .wait_timeout_while(waited, remaining, |slots| {
                    slots
                        .get(self.id)
                        .is_some_and(|slot| !slot.closed && slot.queue.is_empty())
                }) {
                Ok(waited) => waited,
                Err(poisoned) => poisoned.into_inner(),
            };
            waited = next;
            if outcome.timed_out() {
                return None;
            }
        }
    }
}

impl Drop for VideoFanoutRx {
    fn drop(&mut self) {
        if let Some(slot) = lock(&self.inner.slots).get_mut(self.id) {
            slot.closed = true;
            slot.queue.clear();
        }
        self.inner.ready.notify_all();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

