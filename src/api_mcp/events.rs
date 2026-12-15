//! Bounded monotonic event ring buffer and async wakeup bus for MCP clients.
//!
//! This is a wiring seam: `runtime-calls` owns the live Zalo event producers and the
//! long-poll/wait helpers. The transport slice only needs the buffer, the broadcast
//! wakeup and the filtered replay query used by resources and SSE.

use std::collections::VecDeque;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::broadcast;

const MAX_EVENT_RING: usize = 1000;

/// Real-time event emitted by `ctdozlite` for MCP polling, long-polling, and SSE notifications.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct McpEvent {
    /// Monotonic cursor assigned by the bus.
    pub cursor: u64,
    /// Unix timestamp in seconds.
    pub ts: i64,
    /// Event kind, e.g. `message_received`, `status`, `scheduled_updated`.
    pub kind: String,
    /// Related thread when the event is thread-scoped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    /// Whether the related thread is a group, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_group: Option<bool>,
    /// Event payload.
    pub data: Value,
}

struct EventBusState {
    latest_cursor: u64,
    ring: VecDeque<McpEvent>,
}

/// Thread-safe event bus combining a bounded replay ring with broadcast wakeups.
pub struct McpEventBus {
    state: Mutex<EventBusState>,
    tx: broadcast::Sender<McpEvent>,
}

impl Default for McpEventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl McpEventBus {
    /// Create an empty event bus starting with latest committed cursor `0`.
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(256);
        Self {
            state: Mutex::new(EventBusState {
                latest_cursor: 0,
                ring: VecDeque::with_capacity(MAX_EVENT_RING),
            }),
            tx,
        }
    }

    /// Append a new event to the ring buffer and notify live subscribers in one serialized step.
    pub fn publish(&self, kind: &str, thread_id: Option<String>, data: Value) -> McpEvent {
        let is_group = data.get("is_group").and_then(Value::as_bool);
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.latest_cursor += 1;
        let ev = McpEvent {
            cursor: guard.latest_cursor,
            ts: crate::login::unix_now(),
            kind: kind.to_string(),
            thread_id,
            is_group,
            data,
        };
        if guard.ring.len() >= MAX_EVENT_RING {
            guard.ring.pop_front();
        }
        guard.ring.push_back(ev.clone());
        let _ = self.tx.send(ev.clone());
        ev
    }

    /// Clear buffered historical events while keeping `latest_cursor` monotonic.
    pub fn clear_buffer(&self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.ring.clear();
    }

    /// Return the cursor of the most recently committed event, or `0` if none yet.
    pub fn latest_cursor(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .latest_cursor
    }

    /// Subscribe to newly published events; slow subscribers observe `Lagged` and skip ahead.
    pub fn subscribe(&self) -> broadcast::Receiver<McpEvent> {
        self.tx.subscribe()
    }

    /// Query buffered events strictly newer than `since_cursor` that satisfy `allow_event`,
    /// applying scope filtering before pagination and returning `(events, latest_cursor)`.
    pub fn events_since_filtered<F>(
        &self,
        since_cursor: u64,
        kinds: Option<&[String]>,
        thread_id: Option<&str>,
        limit: usize,
        mut allow_event: F,
    ) -> (Vec<McpEvent>, u64)
    where
        F: FnMut(&McpEvent) -> bool,
    {
        let clamped_limit = limit.clamp(1, 200);
        let target_tid = thread_id.map(str::trim).filter(|s| !s.is_empty());
        let guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let events = guard
            .ring
            .iter()
            .filter(|ev| ev.cursor > since_cursor)
            .filter(|ev| match (kinds, target_tid) {
                (None, None) => true,
                (kinds, tid) => {
                    let kind_ok = kinds.is_none_or(|list| list.iter().any(|k| k == &ev.kind));
                    let tid_ok = tid.is_none_or(|want| {
                        ev.thread_id.as_deref().is_some_and(|got| {
                            got == want
                                || crate::api_mcp::config::normalize_thread_key(got)
                                    == crate::api_mcp::config::normalize_thread_key(want)
                        })
                    });
                    kind_ok && tid_ok
                }
            })
            .filter(|ev| allow_event(ev))
            .take(clamped_limit)
            .cloned()
            .collect();
        (events, guard.latest_cursor)
    }
}
