//! Regression tests for native Zalo contact cards (`chat.contact`, msgType 6):
//! sync normalization retains uid/text/kind through SQLite hydration, and an
//! outgoing contact card round-trips ChatMessage -> stored row -> ChatMessage.

use zalo_rust::chat::{ChatMessage, Thread};
use zalo_rust::message_model::MessageKind;
use zalo_rust::store::{MessageStore, StoredMessage, StoredThread};
use zalo_rust::sync_proto::{
    sync2_message_to_stored_message, Sync2Attach, Sync2MessageRecord, Sync2MetaData, ZNoiseIdMap,
};

#[test]
fn sync2_contact_card_retains_uid_text_and_kind_through_hydrate() {
    let rec = Sync2MessageRecord {
        sender_id: "200002".to_string(),
        client_id: 1_733_200_002_001,
        msg_status: 1,
        msg_type: 12,
        timestamp: 1_733_200_002_000,
        global_id: "9001001".to_string(),
        content: String::new(),
        meta: Some(Sync2MetaData {
            attachs: vec![Sync2Attach {
                action: Some("recommened.user".to_string()),
                params: Some("300003".to_string()),
                title: Some("Nguyễn Văn An".to_string()),
                ..Default::default()
            }],
            ..Default::default()
        }),
    };
    let stored = sync2_message_to_stored_message(
        &rec,
        "oneone_200002",
        "100001",
        "Me",
        "Bob",
        &ZNoiseIdMap::default(),
    )
    .expect("contact record converts to stored message");
    assert_eq!(stored.msg_type, "chat.contact");
    assert_eq!(stored.text, "[Danh thiếp] Nguyễn Văn An");
    let raw: serde_json::Value =
        serde_json::from_str(&stored.raw_json).expect("raw_json is a JSON object");
    assert_eq!(raw.get("contact_uid").and_then(|v| v.as_str()), Some("300003"));

    let thread_id = stored.thread_id.clone();
    let mut store = MessageStore::open(":memory:").expect("open memory store");
    store
        .upsert_sync_batch(
            &[StoredThread {
                thread_id: thread_id.clone(),
                name: "Bob".to_string(),
                is_group: false,
                last_ts: stored.ts,
                ..Default::default()
            }],
            &[stored],
        )
        .expect("upsert sync2 contact card");

    let mut hydrated = Thread {
        id: thread_id,
        name: "Bob".to_string(),
        ..Default::default()
    };
    store.hydrate_single_thread(&mut hydrated, 50).expect("hydrate");
    assert_eq!(hydrated.messages.len(), 1);
    let loaded = &hydrated.messages[0];
    assert_eq!(loaded.kind, MessageKind::Contact);
    assert_eq!(loaded.contact_uid.as_deref(), Some("300003"));
    assert_eq!(loaded.text, "[Danh thiếp] Nguyễn Văn An");
}

#[test]
fn outgoing_contact_card_survives_store_round_trip() {
    let msg = ChatMessage {
        id: "out_1700000000200".to_string(),
        sender: "Tôi".to_string(),
        text: "[Danh thiếp] Nguyễn Văn An".to_string(),
        ts: 1_733_200_003_000,
        is_outgoing: true,
        kind: MessageKind::Contact,
        contact_uid: Some("300003".to_string()),
        ..Default::default()
    };
    let mut stored = StoredMessage::from(&msg);
    assert_eq!(stored.msg_type, "chat.contact");
    let raw: serde_json::Value =
        serde_json::from_str(&stored.raw_json).expect("raw_json is a JSON object");
    assert_eq!(raw.get("contact_uid").and_then(|v| v.as_str()), Some("300003"));
    stored.thread_id = "200002".to_string();

    let mut store = MessageStore::open(":memory:").expect("open memory store");
    store
        .upsert_sync_batch(
            &[StoredThread {
                thread_id: "200002".to_string(),
                name: "Bob".to_string(),
                is_group: false,
                last_ts: msg.ts,
                ..Default::default()
            }],
            &[stored],
        )
        .expect("upsert outgoing contact card");

    let mut hydrated = Thread {
        id: "200002".to_string(),
        name: "Bob".to_string(),
        ..Default::default()
    };
    store.hydrate_single_thread(&mut hydrated, 50).expect("hydrate");
    assert_eq!(hydrated.messages.len(), 1);
    let loaded = &hydrated.messages[0];
    assert_eq!(loaded.kind, MessageKind::Contact);
    assert_eq!(loaded.contact_uid.as_deref(), Some("300003"));
    assert_eq!(loaded.text, "[Danh thiếp] Nguyễn Văn An");
}
