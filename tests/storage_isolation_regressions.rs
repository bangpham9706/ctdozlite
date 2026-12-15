use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Mutex;
use zalo_rust::chat::{
    load_threads_cache_for, merge_previews_for_account, save_threads_cache_for, ChatMessage,
    Thread,
};
use zalo_rust::store::{persist_threads, MessageStore, StoredMessage, StoredThread};
use zalo_rust::sync_proto::{sync2_message_to_stored_message, Sync2MessageRecord, ZNoiseIdMap};

static CWD_LOCK: Mutex<()> = Mutex::new(());

struct TempWorkspace {
    prev_cwd: PathBuf,
    dir: PathBuf,
}

impl TempWorkspace {
    fn enter(tag: &str) -> Self {
        let prev_cwd = std::env::current_dir().unwrap();
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "ctdozlite-isolation-{tag}-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_current_dir(&dir).unwrap();
        Self { prev_cwd, dir }
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.prev_cwd);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn create_v7_db(path: &std::path::Path) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "PRAGMA user_version = 7;
         CREATE TABLE messages (
             msg_id TEXT PRIMARY KEY,
             thread_id TEXT NOT NULL,
             sender_id TEXT,
             sender_name TEXT,
             text TEXT,
             msg_type TEXT,
             ts INTEGER,
             is_outgoing INTEGER,
             raw_json TEXT,
             startup_snapshot_json TEXT NOT NULL DEFAULT ''
         );
         CREATE INDEX idx_thread_ts ON messages(thread_id, ts);
         CREATE TABLE threads (
             thread_id TEXT PRIMARY KEY,
             name TEXT,
             is_group INTEGER,
             last_ts INTEGER,
             vanish_duration_sec INTEGER NOT NULL DEFAULT 0,
             vanish_started_at_sec INTEGER NOT NULL DEFAULT 0,
             last_read_msg_id TEXT NOT NULL DEFAULT '',
             contact_name INTEGER NOT NULL DEFAULT 0
         );",
    )
    .unwrap();
}

#[test]
fn sqlite_owner_guard_rejects_cross_account_writes() {
    let _guard = CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let ws = TempWorkspace::enter("owner-guard");
    let db_path = ws.dir.join("111_history.db");

    {
        let mut store = MessageStore::open(db_path.to_str().unwrap()).unwrap();
        store.ensure_storage_owner("111").unwrap();
        assert_eq!(store.storage_owner().as_deref(), Some("111"));
    }

    {
        let mut store = MessageStore::open(db_path.to_str().unwrap()).unwrap();
        store.ensure_storage_owner("111").unwrap();
        let err = store.ensure_storage_owner("222").unwrap_err();
        assert!(err.to_string().contains("tài khoản khác"));
        assert_eq!(store.storage_owner().as_deref(), Some("111"));
    }
}

#[test]
fn schema_v8_migration_heals_duplicates_and_bad_senders() {
    let _guard = CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let ws = TempWorkspace::enter("v8-heal");
    let db_path = ws.dir.join("heal_history.db");
    create_v7_db(&db_path);

    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "INSERT INTO threads (thread_id, name, is_group, last_ts) VALUES (?1, ?2, 0, ?3)",
            params!["995144610173421775", "Nguyễn Thị Dung", 1_795_977_678_000_i64],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO threads (thread_id, name, is_group, last_ts) VALUES (?1, ?2, 1, ?3)",
            params!["555000111222333444", "Nhóm Dự Án", 1_795_977_678_000_i64],
        )
        .unwrap();

        conn.execute(
            "INSERT INTO messages (msg_id, thread_id, sender_id, sender_name, text, msg_type, ts, is_outgoing, raw_json)
             VALUES (?1, ?2, ?3, ?4, ?5, 'chat.text', ?6, 0, ?7)",
            params![
                "1795977678361",
                "995144610173421775",
                "Hội thoại 99514461",
                "Hội thoại 99514461",
                "Xin chào",
                1_795_977_678_361_i64,
                r#"{"cliMsgId":"1795977678361"}"#
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages (msg_id, thread_id, sender_id, sender_name, text, msg_type, ts, is_outgoing, raw_json)
             VALUES (?1, ?2, ?3, ?4, ?5, 'chat.text', ?6, 0, ?7)",
            params![
                "8543437613506",
                "995144610173421775",
                "Hội thoại 99514461",
                "Hội thoại 99514461",
                "Xin chào",
                1_795_977_678_361_i64,
                r#"{"msgId":"8543437613506","cliMsgId":"1795977678361"}"#
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages (msg_id, thread_id, sender_id, sender_name, text, msg_type, ts, is_outgoing, raw_json)
             VALUES (?1, ?2, ?3, ?4, ?5, 'chat.text', ?6, 1, '')",
            params![
                "local_1795977679000",
                "995144610173421775",
                "0",
                "Nguyễn Thị Dung",
                "Mình gửi lại nhé",
                1_795_977_679_000_i64
            ],
        )
        .unwrap();
    }

    let mut store = MessageStore::open(db_path.to_str().unwrap()).unwrap();
    let user_ver: i64 = store
        .conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(user_ver, 11);

    let msgs = store.messages_for("995144610173421775", 50).unwrap();
    assert_eq!(
        msgs.len(),
        2,
        "duplicate cliMsgId + globalMsgId rows must collapse to 2 unique messages"
    );

    let canonical = msgs.iter().find(|m| m.msg_id == "8543437613506").unwrap();
    assert_eq!(canonical.sender_id, "995144610173421775");
    assert!(!canonical.sender_name.starts_with("Hội thoại "));
    let cli_col: String = store
        .conn
        .query_row(
            "SELECT COALESCE(cli_msg_id, '') FROM messages WHERE msg_id = '8543437613506'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(cli_col, "1795977678361");

    let outgoing = msgs
        .iter()
        .find(|m| m.msg_id == "local_1795977679000")
        .unwrap();
    assert_eq!(outgoing.sender_name, "Tôi");

    persist_threads(
        &mut store,
        &[Thread {
            id: "555000111222333444".to_owned(),
            name: "Nhóm Dự Án".to_owned(),
            is_group: false,
            ..Default::default()
        }],
    )
    .unwrap();
    let persisted_group_flag: i64 = store
        .conn
        .query_row(
            "SELECT is_group FROM threads WHERE thread_id = '555000111222333444'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(persisted_group_flag, 1);
}

#[test]
fn upsert_promotes_local_and_client_id_aliases() {
    let mut store = MessageStore::open(":memory:").unwrap();
    store
        .upsert_thread(&StoredThread {
            thread_id: "333444555666".to_owned(),
            name: "Peer B".to_owned(),
            is_group: false,
            last_ts: 1_795_977_678_000,
            ..Default::default()
        })
        .unwrap();

    store
        .upsert_message(&StoredMessage {
            msg_id: "local_1795977678000".to_owned(),
            thread_id: "333444555666".to_owned(),
            sender_id: "0".to_owned(),
            sender_name: "Tôi".to_owned(),
            text: "Xin chào đồng bộ".to_owned(),
            msg_type: "text".to_owned(),
            ts: 1_795_977_678_000,
            is_outgoing: true,
            raw_json: r#"{"cli_msg_id":"1795977678000"}"#.to_owned(),
        })
        .unwrap();

    store
        .upsert_message(&StoredMessage {
            msg_id: "8543437619999".to_owned(),
            thread_id: "333444555666".to_owned(),
            sender_id: "0".to_owned(),
            sender_name: "Tôi".to_owned(),
            text: "Xin chào đồng bộ".to_owned(),
            msg_type: "text".to_owned(),
            ts: 1_795_977_678_120,
            is_outgoing: true,
            raw_json: r#"{"cliMsgId":"1795977678000","msgId":"8543437619999"}"#.to_owned(),
        })
        .unwrap();

    let rows = store.messages_for("333444555666", 20).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].msg_id, "8543437619999");
    let cli_col: String = store
        .conn
        .query_row(
            "SELECT COALESCE(cli_msg_id, '') FROM messages WHERE msg_id = '8543437619999'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(cli_col, "1795977678000");
}

#[test]
fn save_threads_cache_is_summary_only_and_refuses_unscoped_write() {
    let _guard = CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _ws = TempWorkspace::enter("summary-json");

    let sample_threads = vec![Thread {
        id: "7518545940799845719".to_owned(),
        name: "Nguyễn Văn A".to_owned(),
        messages: vec![ChatMessage {
            id: "8543437610001".to_owned(),
            sender: "Nguyễn Văn A".to_owned(),
            text: "Tin nhắn mới nhất".to_owned(),
            time: "10:15".to_owned(),
            ts: 1_795_977_700_000,
            ..Default::default()
        }],
        ..Default::default()
    }];

    save_threads_cache_for("", &sample_threads);
    assert!(
        !std::path::Path::new("threads_cache.json").exists(),
        "empty UIN must never create unscoped root threads_cache.json"
    );

    save_threads_cache_for("111000111", &sample_threads);
    let raw = std::fs::read_to_string("accounts/111000111_threads.json").unwrap();
    let parsed: Vec<Thread> = serde_json::from_str(&raw).unwrap();
    assert_eq!(parsed.len(), 1);
    assert!(
        parsed[0].messages.is_empty(),
        "threads JSON must store summary metadata only"
    );
    assert_eq!(parsed[0].presentation.last_message_ts, 1_795_977_700_000);
    assert_eq!(parsed[0].preview, "Tin nhắn mới nhất");

    std::fs::write("session.json", r#"{"login":{"uin":"111000111"}}"#).unwrap();
    std::fs::write("threads_cache.json", &raw).unwrap();
    assert!(
        load_threads_cache_for("").is_empty(),
        "empty UIN must not fall back to root threads_cache.json when accounts/*.json exists"
    );
}

#[test]
fn merge_previews_for_account_routes_incoming_and_outgoing_correctly() {
    let self_uin = "769390114667130285";
    let peer_uin = "888888888888888888";
    let mut threads = vec![Thread {
        id: peer_uin.to_owned(),
        name: "Đỗ Xuân Oanh".to_owned(),
        ..Default::default()
    }];

    let payload = json!({
        "data": {
            "msgs": [
                {
                    "msgId": "9001",
                    "cliMsgId": "1795977800001",
                    "uidFrom": peer_uin,
                    "idTo": self_uin,
                    "dName": "Đỗ Xuân Oanh",
                    "content": "Chào bạn",
                    "ts": 1_795_977_800_001_i64,
                    "msgType": "chat.text"
                },
                {
                    "msgId": "9002",
                    "cliMsgId": "1795977800002",
                    "uidFrom": self_uin,
                    "idTo": peer_uin,
                    "dName": "Đỗ Xuân Oanh",
                    "content": "Chào lại nhé",
                    "ts": 1_795_977_800_002_i64,
                    "msgType": "chat.text"
                }
            ]
        }
    });

    merge_previews_for_account(&mut threads, &payload, Some(self_uin));
    assert_eq!(
        threads.len(),
        1,
        "must not synthesize a phantom conversation for self_uin"
    );
    let peer = &threads[0];
    assert_eq!(peer.id, peer_uin);
    assert_eq!(peer.messages.len(), 2);

    let incoming = peer.messages.iter().find(|m| m.id == "9001").unwrap();
    assert!(!incoming.is_outgoing);
    assert_eq!(incoming.sender, "Đỗ Xuân Oanh");

    let outgoing = peer.messages.iter().find(|m| m.id == "9002").unwrap();
    assert!(outgoing.is_outgoing);
    assert_eq!(outgoing.sender, "Tôi");
}

#[test]
fn sync2_mapper_strips_placeholder_sender_and_records_cli_msg_id() {
    let noise_map = ZNoiseIdMap::default();
    let rec = Sync2MessageRecord {
        sender_id: "995144610173421775".to_owned(),
        client_id: 1_795_977_678_361,
        msg_status: 1,
        msg_type: 0,
        timestamp: 1_795_977_678_361,
        global_id: "8543437613506".to_owned(),
        content: "Xin chào".to_owned(),
        meta: None,
    };

    let stored = sync2_message_to_stored_message(
        &rec,
        "oneone/995144610173421775",
        "769390114667130285",
        "Đỗ Thành",
        "Hội thoại 99514461",
        &noise_map,
    )
    .expect("valid sync2 text message must decode");

    assert_eq!(stored.sender_id, "995144610173421775");
    assert_eq!(stored.sender_name, "");
    let raw: Value = serde_json::from_str(&stored.raw_json).unwrap();
    assert_eq!(raw["cli_msg_id"], "1795977678361");
}

#[test]
fn app_settings_isolates_thread_preferences_per_uin() {
    let initial = json!({
        "pinned_threads": ["1000000000000000001", "1000000000000000002"],
        "muted_threads": { "1000000000000000001": 1_800_000_000_i64 },
        "hidden_threads": ["1000000000000000003"],
        "thread_labels": { "1000000000000000001": "VIP" },
        "chat_folders": [{
            "name": "Work A",
            "labels": ["VIP"],
            "only_direct": true,
            "only_groups": false,
            "only_unread": false
        }],
        "active_chat_folder": "Work A"
    })
    .to_string();

    let after_a = zalo_rust::gui::switch_account_settings_json(
        &initial,
        None,
        "111000111",
        1_795_977_678,
    )
    .unwrap();
    let v_a: Value = serde_json::from_str(&after_a).unwrap();
    assert_eq!(
        v_a["pinned_threads"],
        json!(["1000000000000000001", "1000000000000000002"])
    );

    let after_b = zalo_rust::gui::switch_account_settings_json(
        &after_a,
        Some("111000111"),
        "222000222",
        1_795_977_678,
    )
    .unwrap();
    let v_b: Value = serde_json::from_str(&after_b).unwrap();
    assert_eq!(v_b["pinned_threads"], json!([]));
    assert_eq!(v_b["muted_threads"], json!({}));
    assert_eq!(v_b["hidden_threads"], json!([]));
    assert_eq!(v_b["thread_labels"], json!({}));
    assert_eq!(v_b["chat_folders"], json!([]));
    assert_eq!(v_b["active_chat_folder"], json!(""));

    let mut b_edited: Value = v_b;
    b_edited["pinned_threads"] = json!(["2000000000000000001"]);
    b_edited["hidden_threads"] = json!(["2000000000000000002"]);
    let back_to_a = zalo_rust::gui::switch_account_settings_json(
        &b_edited.to_string(),
        Some("222000222"),
        "111000111",
        1_795_977_678,
    )
    .unwrap();
    let v_back: Value = serde_json::from_str(&back_to_a).unwrap();
    assert_eq!(
        v_back["pinned_threads"],
        json!(["1000000000000000001", "1000000000000000002"])
    );
    assert_eq!(v_back["hidden_threads"], json!(["1000000000000000003"]));
    assert_eq!(v_back["thread_labels"], json!({ "1000000000000000001": "VIP" }));
    assert_eq!(v_back["active_chat_folder"], json!("Work A"));
    assert_eq!(
        v_back["pinned_threads_by_uin"]["222000222"],
        json!(["2000000000000000001"])
    );
}
