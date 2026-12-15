//! Exact quoted-message lookup within the currently loaded conversation.
use crate::chat::ChatMessage;
use serde_json::Value;

fn exact_id(value: &Value) -> Option<String> {
    match value {
        Value::String(id) if !id.is_empty() => Some(id.clone()),
        Value::Number(id) if id.is_u64() || id.is_i64() => Some(id.to_string()),
        _ => None,
    }
}

/// Resolve a reference only when exactly one loaded message matches any ID namespace.
/// Text, timestamps, numeric coercion and namespace preference never disambiguate IDs.
pub fn unique_reference_index(messages: &[ChatMessage], reference: &str) -> Option<usize> {
    if !valid_reference(reference) {
        return None;
    }
    let mut matches = messages.iter().enumerate().filter(|(_, message)| {
        message.id == reference
            || message.storage_message_id() == reference
            || message.client_message_id == reference
            || [&message.wire_ref.server_id, &message.wire_ref.client_id]
                .into_iter()
                .flatten()
                .any(|id| exact_id(id).as_deref() == Some(reference))
    });
    let (index, _) = matches.next()?;
    matches.next().is_none().then_some(index)
}

/// Khớp 1 tin với reference: id → client_message_id → wire ids.
/// Dùng cho MessageTranslated (msg id có thể là client id khi tin vừa gửi).
pub fn message_matches_reference(message: &ChatMessage, reference: &str) -> bool {
    if !valid_reference(reference) {
        return false;
    }
    if message.id == reference || message.client_message_id == reference {
        return true;
    }
    [&message.wire_ref.server_id, &message.wire_ref.client_id]
        .into_iter()
        .flatten()
        .any(|id| exact_id(id).as_deref() == Some(reference))
}

fn valid_reference(reference: &str) -> bool {
    !reference.trim().is_empty() && !reference.bytes().all(|byte| byte == b'0')
}

fn reply_reference(quote: &Value) -> Option<String> {
    ["cliMsgId", "globalMsgId", "msgId"]
        .into_iter()
        .filter_map(|key| quote.get(key).and_then(exact_id))
        .find(|id| valid_reference(id))
}

/// Read an explicit reply reference, preserving its original ID representation.
pub fn message_reply_reference(message: &ChatMessage) -> Option<String> {
    message
        .reply_to_id
        .as_ref()
        .filter(|id| valid_reference(id))
        .cloned()
        .or_else(|| {
            message
                .wire_ref
                .fields
                .get("quote")
                .and_then(reply_reference)
        })
        .or_else(|| {
            message
                .history_source
                .as_ref()
                .and_then(|raw| raw.pointer("/meta/quote"))
                .and_then(reply_reference)
        })
}

/// Widen the newest-message window enough to lay out the target and preceding context.
pub(crate) fn render_limit_for_target(current: usize, count: usize, target: usize) -> usize {
    current.max(count.saturating_sub(target.saturating_sub(3)))
}

/// Newest-message window of the open chat after a merge.
///
/// A background merge (history, socket sync filling gaps) grows the window only by rows newer
/// than the newest row it held, so rows landing above or between drawn rows stay undrawn and
/// the drawn height, and the view, stay put. Growing by every added row drew them all: the
/// view jumped up and snapped back per batch. An empty thread (`old_newest_ts` `None`) keeps
/// its window. A "Tải thêm" result (`explicit`) grows by `added`, drawing what it fetched.
/// Raw `ts`, as `merge_thread_into` sorts by it, so newer rows are the drawn suffix.
pub fn render_limit_after_merge(
    messages: &[ChatMessage],
    old_newest_ts: Option<i64>,
    current: usize,
    added: usize,
    explicit: bool,
) -> usize {
    if explicit {
        return current + added;
    }
    old_newest_ts.map_or(current, |newest| {
        current + messages.iter().filter(|m| m.ts > newest).count()
    })
}

/// Next match position for in-chat search prev/next cycling, wrapping around.
///
/// Forward from no position lands on the first match and backward on the
/// last; a stale position past the end clamps into range before stepping.
/// Returns `None` when there are no matches.
pub fn cycle_search_position(
    current: Option<usize>,
    total: usize,
    backward: bool,
) -> Option<usize> {
    if total == 0 {
        return None;
    }
    match current {
        None => Some(if backward { total - 1 } else { 0 }),
        Some(pos) => {
            let pos = pos.min(total - 1);
            Some(if backward {
                if pos == 0 {
                    total - 1
                } else {
                    pos - 1
                }
            } else {
                (pos + 1) % total
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cycle_search_position_wraps_both_directions() {
        assert_eq!(cycle_search_position(None, 0, false), None);
        assert_eq!(cycle_search_position(None, 0, true), None);
        assert_eq!(cycle_search_position(None, 3, false), Some(0));
        assert_eq!(cycle_search_position(None, 3, true), Some(2));
        assert_eq!(cycle_search_position(Some(0), 3, false), Some(1));
        assert_eq!(cycle_search_position(Some(2), 3, false), Some(0));
        assert_eq!(cycle_search_position(Some(2), 3, true), Some(1));
        assert_eq!(cycle_search_position(Some(0), 3, true), Some(2));
        assert_eq!(cycle_search_position(Some(99), 3, false), Some(0));
        assert_eq!(cycle_search_position(Some(99), 3, true), Some(1));
        assert_eq!(cycle_search_position(Some(0), 1, false), Some(0));
    }

    #[test]
    fn render_limit_for_target_keeps_at_least_three_of_context() {
        assert_eq!(render_limit_for_target(10, 100, 90), 13);
        assert_eq!(render_limit_for_target(50, 100, 90), 50);
        assert_eq!(render_limit_for_target(150, 40, 0), 150);
    }

    #[test]
    fn unique_reference_index_accepts_backup_storage_id() {
        let mut restored = ChatMessage {
            id: "srv1".to_string(),
            ..Default::default()
        };
        restored.backup_local_id = Some("backup:1".to_string());
        let messages = vec![restored];
        assert_eq!(unique_reference_index(&messages, "srv1"), Some(0));
        assert_eq!(unique_reference_index(&messages, "backup:1"), Some(0));
        assert_eq!(unique_reference_index(&messages, "missing"), None);
    }
}
