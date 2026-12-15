//! Sync hardening regressions: restart-history window trimming, stale sync-id/epoch
//! rejection, crash-recovery re-import idempotence and read-point/vanish preservation.
//!
//! Deterministic by construction: every time-sensitive path is driven with explicit
//! `Instant` values passed to the `_at` engine APIs - no sleeps, no wall-clock asserts.

use std::time::{Duration, Instant};

use zalo_rust::account_manager::{account_epoch, set_active_uin};
use zalo_rust::chat::{
    merge_thread_into, ChatMessage, SyncControlEventV2, Thread, VanishSetting,
};
use zalo_rust::history_sync::{
    compute_local_db_window, current_v2_session_generation, has_current_v2_session,
    history_window_edge, publish_v2_session_if_current, reset_for_account_switch,
    trim_below_window,
};
use zalo_rust::scheduler::ScheduledDispatchScope;
use zalo_rust::session::{LoginInfo, Session};
use zalo_rust::store::{
    merge_stored_read_point, persist_received_messages, MessageStore, StoredMessage, StoredThread,
};
use zalo_rust::sync_state::{SyncSessionOptions, SyncSessionRegistry, BATCH_TYPE_MESSAGE};
use zalo_rust::sync_v2_crypto::SyncCurveKeyPair;
use zalo_rust::unread::UnreadState;

const BASE_TS: i64 = 1_700_000_000_000;

/// Serializes the tests that touch the process-global account activation state
/// (active uin, account epoch, Sync V2 generation and session registry).
static ACCOUNT_GLOBALS: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn lock_account_globals() -> std::sync::MutexGuard<'static, ()> {
    ACCOUNT_GLOBALS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn sample_stored_msg(thread_id: &str, msg_id: &str, text: &str, ts: i64) -> StoredMessage {
    StoredMessage {
        msg_id: msg_id.into(),
        thread_id: thread_id.into(),
        sender_id: "u1".into(),
        sender_name: "Alice".into(),
        text: text.into(),
        msg_type: "chat.text".into(),
        ts,
        is_outgoing: false,
        raw_json: String::new(),
    }
}

fn window_row(i: i64) -> ChatMessage {
    ChatMessage {
        id: format!("{}", 10_000 + i),
        text: format!("{}", 10_000 + i),
        ts: BASE_TS + i * 1000,
        ..Default::default()
    }
}

fn test_keypair(seed: u8) -> SyncCurveKeyPair {
    SyncCurveKeyPair::from_private_bytes([seed; 32])
}

/// 1500 stored rows; the held thread has the newest 50 plus a stale block of the
/// oldest 20. Hydrating the newest window, merging and trimming must leave exactly
/// `load_limit` contiguous newest rows, with the stale block gone.
#[test]
fn restart_history_trims_stale_block_to_contiguous_newest_window() {
    let mut store = MessageStore::open(":memory:").unwrap();
    for i in 1..=1500_i64 {
        let id = format!("{}", 10_000 + i);
        store
            .upsert_message(&sample_stored_msg("g1", &id, &id, BASE_TS + i * 1000))
            .unwrap();
    }
    let mut held = Thread {
        id: "g1".into(),
        is_group: true,
        messages: (1..=20).chain(1451..=1500).map(window_row).collect(),
        ..Default::default()
    };
    let load_limit = compute_local_db_window(held.messages.len(), 0);
    let mut loaded = Thread {
        id: "g1".into(),
        is_group: true,
        ..Default::default()
    };
    let raw_db_rows = store.hydrate_single_thread(&mut loaded, load_limit).unwrap();
    assert_eq!(raw_db_rows, load_limit);
    let edge =
        history_window_edge(true, raw_db_rows, load_limit, &loaded.messages).expect("full read");
    merge_thread_into(&mut held, loaded, true);
    trim_below_window(&mut held.messages, edge);

    assert_eq!(held.messages.len(), load_limit);
    let expected: Vec<String> = (1001..=1500).map(|i| window_row(i).id).collect();
    let actual: Vec<String> = held.messages.iter().map(|m| m.id.clone()).collect();
    assert_eq!(actual, expected);
}

/// A short SQLite read (raw rows below `load_limit`) is not a trustworthy window:
/// no edge is produced, so the stale block held in RAM stays instead of being trimmed.
#[test]
fn restart_history_short_read_has_no_window_edge_and_keeps_held_rows() {
    let mut store = MessageStore::open(":memory:").unwrap();
    for i in 1..=100_i64 {
        let id = format!("{}", 10_000 + i);
        store
            .upsert_message(&sample_stored_msg("g1", &id, &id, BASE_TS + i * 1000))
            .unwrap();
    }
    // Stale block older than every stored row.
    let stale: Vec<ChatMessage> = (1..=20_i64)
        .map(|i| ChatMessage {
            id: format!("stale-{i}"),
            ts: BASE_TS - 20_000 + i * 1000,
            ..Default::default()
        })
        .collect();
    let mut held = Thread {
        id: "g1".into(),
        is_group: true,
        messages: stale
            .into_iter()
            .chain((51..=100_i64).map(window_row))
            .collect(),
        ..Default::default()
    };
    let load_limit = compute_local_db_window(held.messages.len(), 0);
    let mut loaded = Thread {
        id: "g1".into(),
        is_group: true,
        ..Default::default()
    };
    let raw_db_rows = store.hydrate_single_thread(&mut loaded, load_limit).unwrap();
    assert_eq!(raw_db_rows, 100);
    let edge = history_window_edge(true, raw_db_rows, load_limit, &loaded.messages);
    assert_eq!(edge, None);
    if let Some(edge) = edge {
        trim_below_window(&mut held.messages, edge);
    }
    assert_eq!(held.messages.len(), 70);
    assert!(held.messages.iter().any(|m| m.id == "stale-1"));
}

/// After the account-switch reset no session exists, so a batch event carrying the
/// old sync_id is consumed by nobody and the old session counts are gone.
#[test]
fn reset_registry_drops_batches_for_the_old_sync_id() {
    let t0 = Instant::now();
    let registry = SyncSessionRegistry::new();
    let _rx = registry.register_session(
        "sync-old".to_string(),
        test_keypair(1),
        SyncSessionOptions::default(),
    );
    let batch = SyncControlEventV2::SyncV2Batch {
        url: "https://files-wpa.chat.zalo.me/b0".to_string(),
        sync_id: "sync-old".to_string(),
        batch_type: BATCH_TYPE_MESSAGE,
        idx: Some(0),
        is_last: false,
    };
    assert_eq!(
        registry.apply_control_event_at(&batch, t0 + Duration::from_millis(10)),
        1
    );
    assert!(registry
        .with_session_mut("sync-old", |session| {
            session.record_imported_messages_at(7, t0 + Duration::from_millis(20));
        })
        .is_some());
    let before = registry.snapshot("sync-old").expect("session snapshot");
    assert_eq!(before.received_batches, 1);
    assert_eq!(before.imported_messages, 7);

    registry.reset_for_account_switch();
    assert_eq!(registry.session_count(), 0);
    assert_eq!(registry.active_sync_id(), None);
    assert!(registry.snapshot("sync-old").is_none());
    assert_eq!(
        registry.apply_control_event_at(&batch, t0 + Duration::from_millis(30)),
        0
    );
    assert_eq!(registry.session_count(), 0);
    assert!(registry
        .check_timeouts_at(t0 + Duration::from_secs(600))
        .is_empty());
}

/// A stale sync_id event must not be routed into the session of the new sync run,
/// while an event for the new sync_id is still applied normally.
#[test]
fn stale_sync_id_batch_does_not_touch_a_new_session() {
    let t0 = Instant::now();
    let registry = SyncSessionRegistry::new();
    let _rx = registry.register_session(
        "sync-new".to_string(),
        test_keypair(2),
        SyncSessionOptions::default(),
    );
    let stale = SyncControlEventV2::SyncV2Batch {
        url: "https://files-wpa.chat.zalo.me/old".to_string(),
        sync_id: "sync-old".to_string(),
        batch_type: BATCH_TYPE_MESSAGE,
        idx: Some(0),
        is_last: true,
    };
    assert_eq!(
        registry.apply_control_event_at(&stale, t0 + Duration::from_millis(10)),
        0
    );
    let untouched = registry.snapshot("sync-new").expect("new session snapshot");
    assert_eq!(untouched.received_batches, 0);
    assert_eq!(untouched.imported_messages, 0);

    let fresh = SyncControlEventV2::SyncV2Batch {
        url: "https://files-wpa.chat.zalo.me/new".to_string(),
        sync_id: "sync-new".to_string(),
        batch_type: BATCH_TYPE_MESSAGE,
        idx: Some(0),
        is_last: false,
    };
    assert_eq!(
        registry.apply_control_event_at(&fresh, t0 + Duration::from_millis(20)),
        1
    );
    assert_eq!(
        registry
            .snapshot("sync-new")
            .expect("new session snapshot")
            .received_batches,
        1
    );
}

/// The account-switch reset bumps the Sync V2 generation, and an account switch
/// bumps the account epoch: publishers that captured the previous pair are rejected.
/// Restores identity and Sync V2 state before releasing the global test lock.
#[test]
fn reset_generation_and_account_epoch_reject_stale_sync_state() {
    let _lock = lock_account_globals();
    let gen_before = current_v2_session_generation();
    reset_for_account_switch();
    let gen_after = current_v2_session_generation();
    assert_eq!(gen_after, gen_before.wrapping_add(1));
    assert!(!has_current_v2_session());

    assert!(!publish_v2_session_if_current(
        "",
        account_epoch(),
        gen_before,
        None,
        b"stale-generation-record"
    ));
    assert!(!has_current_v2_session());
    assert!(publish_v2_session_if_current(
        "",
        account_epoch(),
        gen_after,
        None,
        b"current-generation-record"
    ));
    assert!(has_current_v2_session());

    set_active_uin("user-1");
    let epoch_before = account_epoch();
    set_active_uin("user-2");
    assert_ne!(account_epoch(), epoch_before);
    assert!(!publish_v2_session_if_current(
        "user-2",
        epoch_before,
        gen_after,
        None,
        b"stale-epoch-record"
    ));
    assert!(!publish_v2_session_if_current(
        "user-1",
        account_epoch(),
        gen_after,
        None,
        b"stale-account-record"
    ));
    assert!(publish_v2_session_if_current(
        "user-2",
        account_epoch(),
        gen_after,
        None,
        b"current-account-record"
    ));
    set_active_uin("");
    reset_for_account_switch();
}

/// A dispatch scope is bound to one account activation: it stays current for the
/// account that captured it and is rejected after a switch to another account,
/// even when a later switch returns to the same uin.
#[test]
fn scheduled_dispatch_scope_rejects_a_switched_account_activation() {
    let _lock = lock_account_globals();
    set_active_uin("user-1");
    let mut session = Session::new(false, false, false).expect("create session");
    session.login = Some(LoginInfo {
        uin: "user-1".to_string(),
        zpw_enk: String::new(),
        zpw_sek: String::new(),
        display_name: "User 1".to_string(),
        send2me_id: "user-1".to_string(),
        avatar: String::new(),
        phone: String::new(),
    });
    let scope = ScheduledDispatchScope::capture();
    assert!(scope.is_current());
    assert_eq!(scope.account_uin(), "user-1");
    assert!(scope.matches_account("user-1"));
    assert!(scope.matches_session(&session));

    set_active_uin("user-2");
    assert!(!scope.is_current());
    assert!(!scope.matches_account("user-1"));
    assert!(!scope.matches_account("user-2"));
    assert!(
        !scope.matches_session(&session),
        "another activation owns the process"
    );

    set_active_uin("user-1");
    assert!(!scope.is_current());
    assert!(!scope.matches_session(&session));

    set_active_uin("");
    reset_for_account_switch();
}

/// (INV-4) A daemon restart mid-SyncV2 loses the in-memory session; replaying the
/// same import must not duplicate rows because the store upserts by msg_id.
#[test]
fn crash_recovery_reimport_is_idempotent_in_the_store_inv4() {
    let t0 = Instant::now();
    let thread_id = "t-crash";
    let page = Thread {
        id: thread_id.to_string(),
        name: "Group C".to_string(),
        is_group: true,
        messages: (1..=3_i64)
            .map(|i| ChatMessage {
                id: format!("msg-{i}"),
                sender: "user-1".to_string(),
                text: format!("m{i}"),
                ts: BASE_TS + i,
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    let mut store = MessageStore::open(":memory:").unwrap();

    let registry = SyncSessionRegistry::new();
    let _rx = registry.register_session(
        "sync-crash".to_string(),
        test_keypair(3),
        SyncSessionOptions::default(),
    );
    let batch = SyncControlEventV2::SyncV2Batch {
        url: "https://files-wpa.chat.zalo.me/crash".to_string(),
        sync_id: "sync-crash".to_string(),
        batch_type: BATCH_TYPE_MESSAGE,
        idx: Some(0),
        is_last: true,
    };
    assert_eq!(
        registry.apply_control_event_at(&batch, t0 + Duration::from_millis(10)),
        1
    );
    assert!(registry
        .with_session_mut("sync-crash", |session| {
            session.record_imported_messages_at(
                page.messages.len(),
                t0 + Duration::from_millis(20),
            );
        })
        .is_some());
    assert_eq!(
        persist_received_messages(&mut store, std::slice::from_ref(&page)).unwrap(),
        3
    );
    assert_eq!(store.count_messages(thread_id).unwrap(), 3);

    assert!(registry.snapshot("sync-crash").is_some());
    drop(registry);
    // Daemon crash/restart: a fresh registry has no session for the old sync_id.
    let registry = SyncSessionRegistry::new();
    assert_eq!(registry.session_count(), 0);
    assert_eq!(
        registry.apply_control_event_at(&batch, t0 + Duration::from_millis(30)),
        0
    );
    // Replaying the same import after the restart inserts nothing new.
    assert_eq!(persist_received_messages(&mut store, &[page]).unwrap(), 0);
    assert_eq!(store.count_messages(thread_id).unwrap(), 3);
    let mut reloaded = Thread {
        id: thread_id.to_string(),
        ..Default::default()
    };
    store.hydrate_single_thread(&mut reloaded, 50).unwrap();
    let ids: Vec<&str> = reloaded.messages.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, ["msg-1", "msg-2", "msg-3"]);
}

/// A history page must not move the stored read point backwards and must not
/// resurrect a vanish setting the user already cleared.
#[test]
fn history_page_preserves_read_point_and_cleared_vanish() {
    let mut store = MessageStore::open(":memory:").unwrap();
    store
        .upsert_thread_with_vanish_intent(
            &StoredThread {
                thread_id: "t-history".to_string(),
                name: "Group H".to_string(),
                is_group: true,
                last_ts: 10_000,
                vanish_duration_sec: 0,
                vanish_started_at_sec: 0,
                last_read_msg_id: "999999".to_string(),
            },
            true,
        )
        .unwrap();

    let mut page = Thread {
        id: "t-history".to_string(),
        name: "Group H".to_string(),
        is_group: true,
        vanish: Some(VanishSetting {
            duration_sec: 60,
            started_at_sec: 1_600_000_000,
        }),
        ..Default::default()
    };
    page.unread.last_seen_id = Some("111111".to_string());
    page.messages.push(ChatMessage {
        id: "500001".to_string(),
        sender: "Alice".to_string(),
        text: "older history msg".to_string(),
        ts: 5_000,
        ..Default::default()
    });
    persist_received_messages(&mut store, &[page]).unwrap();

    let mut reloaded = Thread {
        id: "t-history".to_string(),
        ..Default::default()
    };
    store.hydrate_single_thread(&mut reloaded, 50).unwrap();
    assert_eq!(reloaded.unread.last_seen_id.as_deref(), Some("999999"));
    assert!(
        reloaded.vanish.is_none(),
        "a history page must not resurrect a vanish setting the user cleared"
    );

    // The RAM read-point merge is monotonic as well.
    let mut unread = UnreadState {
        last_seen_id: Some("999999".to_string()),
        ..Default::default()
    };
    merge_stored_read_point(&mut unread, "111111");
    assert_eq!(unread.last_seen_id.as_deref(), Some("999999"));
    merge_stored_read_point(&mut unread, "1000000");
    assert_eq!(unread.last_seen_id.as_deref(), Some("1000000"));
}
