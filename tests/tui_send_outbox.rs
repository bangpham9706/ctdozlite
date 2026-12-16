//! TUI send identity and failure-marking seams.
//!
//! The TUI used to mint `local_<ts>` bubbles with no client key, so a server
//! echo never matched the in-session bubble and a failed send stayed persisted
//! as sent-looking history. These pure offline checks pin the replacement:
//! one carried client id per send, `out_<cli>` bubble identity, ack adoption by
//! client key, and failure marking by client id. No network, no terminal.

use zalo_rust::chat::{adopt_pending_send_ack, merge_thread_into, ChatMessage, Thread};
use zalo_rust::message_model::DeliveryState;
use zalo_rust::tui::{delivery_marker, optimistic_send_id, pending_bubble_index};

fn pending(cli: &str, text: &str) -> ChatMessage {
    let (id, carried) = optimistic_send_id(cli.parse().expect("numeric cli"));
    ChatMessage {
        id,
        client_message_id: carried,
        sender: "Tôi".into(),
        text: text.into(),
        is_outgoing: true,
        delivery: DeliveryState::Pending,
        ts: 1_000,
        ..Default::default()
    }
}

#[test]
fn optimistic_send_id_is_the_gui_pending_identity() {
    let (id, carried) = optimistic_send_id(42);
    assert_eq!(id, "out_42");
    assert_eq!(carried, "42");
}

#[test]
fn pending_bubble_index_prefers_the_client_id_among_duplicate_texts() {
    let mut thread = Thread::default();
    thread.messages.push(pending("100", "trùng"));
    thread.messages.push(pending("200", "trùng"));
    assert_eq!(
        pending_bubble_index(&thread, "trùng", Some("200")),
        Some(1)
    );
    assert_eq!(
        pending_bubble_index(&thread, "trùng", None),
        Some(0),
        "without a client id the oldest pending bubble wins"
    );
    assert_eq!(pending_bubble_index(&thread, "khác", None), None);
}

#[test]
fn delivery_marker_shows_in_flight_and_failed_states_only() {
    assert!(delivery_marker(DeliveryState::Pending).contains("Đang gửi"));
    assert!(delivery_marker(DeliveryState::Failed).contains("Lỗi gửi"));
    assert_eq!(delivery_marker(DeliveryState::ServerAccepted), "");
    assert_eq!(delivery_marker(DeliveryState::Unknown), "");
}

#[test]
fn pending_bubble_index_falls_back_to_sticker_payload_for_empty_text() {
    let mut thread = Thread::default();
    thread.messages.push(ChatMessage {
        id: "out_7".into(),
        client_message_id: "7".into(),
        is_outgoing: true,
        delivery: DeliveryState::Pending,
        sticker_id: Some(9),
        ..Default::default()
    });
    assert_eq!(pending_bubble_index(&thread, "", None), Some(0));
    assert_eq!(pending_bubble_index(&thread, "", Some("7")), Some(0));
}

#[test]
fn server_ack_adopts_onto_the_out_client_bubble_without_a_duplicate() {
    let mut thread = Thread::default();
    thread.messages.push(pending("555", "xin chào"));
    let ack = ChatMessage {
        id: "srv-9".into(),
        client_message_id: "555".into(),
        sender: "Tôi".into(),
        text: "xin chào".into(),
        is_outgoing: true,
        delivery: DeliveryState::ServerAccepted,
        ..Default::default()
    };
    assert!(
        !adopt_pending_send_ack(&mut thread, &ack),
        "a carried client key is a normal identity match, not a fallback adoption"
    );
    merge_thread_into(
        &mut thread,
        Thread {
            messages: vec![ack],
            ..Default::default()
        },
        false,
    );
    assert_eq!(thread.messages.len(), 1, "ack merges into the bubble");
    assert_eq!(thread.messages[0].id, "srv-9");
    assert_eq!(thread.messages[0].delivery, DeliveryState::ServerAccepted);
}

#[test]
fn failed_bubble_is_visibly_recovered_by_a_late_server_echo() {
    let mut thread = Thread::default();
    let mut bubble = pending("777", "gửi lỗi");
    bubble.delivery = DeliveryState::Failed;
    thread.messages.push(bubble);
    let echo = ChatMessage {
        id: "srv-11".into(),
        client_message_id: "777".into(),
        sender: "Tôi".into(),
        text: "gửi lỗi".into(),
        is_outgoing: true,
        delivery: DeliveryState::ServerAccepted,
        wire_ref: zalo_rust::message_model::WireMessageRef {
            server_id: Some(serde_json::json!("srv-11")),
            ..Default::default()
        },
        ..Default::default()
    };
    merge_thread_into(
        &mut thread,
        Thread {
            messages: vec![echo],
            ..Default::default()
        },
        false,
    );
    assert_eq!(thread.messages.len(), 1);
    assert_eq!(thread.messages[0].delivery, DeliveryState::ServerAccepted);
}

#[test]
fn minted_id_ack_falls_back_to_the_pending_bubble() {
    let mut thread = Thread::default();
    thread.messages.push(pending("888", "[Nhãn dán]"));
    let ack = ChatMessage {
        id: "srv-12".into(),
        client_message_id: "999".into(),
        text: "[Nhãn dán]".into(),
        is_outgoing: true,
        delivery: DeliveryState::ServerAccepted,
        ..Default::default()
    };
    assert!(adopt_pending_send_ack(&mut thread, &ack));
    assert_eq!(thread.messages[0].id, "srv-12");
    assert_eq!(thread.messages[0].client_message_id, "999");
}
