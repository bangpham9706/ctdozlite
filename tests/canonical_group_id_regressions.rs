use rusqlite::Connection;
use tempfile::tempdir;
use zalo_rust::chat::{
    canonical_group_id, canonical_thread_id, deduplicate_threads, group_wire_id, ChatMessage,
    Thread,
};
use zalo_rust::store::{MessageStore, StoredMessage, StoredThread};
use zalo_rust::sync_proto::{
    normalize_sync2_conv_id, parse_partition_conv_id, ConvType, ZNoiseIdMap,
};

#[test]
fn canonical_group_and_wire_id_helpers_strip_and_format_once() {
    assert_eq!(canonical_group_id("888001"), "888001");
    assert_eq!(canonical_group_id("g888001"), "888001");
    assert_eq!(canonical_group_id("G888001"), "888001");
    assert_eq!(canonical_group_id("g_888001"), "888001");
    assert_eq!(canonical_group_id("G_888001"), "888001");
    assert_eq!(canonical_group_id("group_888001"), "888001");
    assert_eq!(canonical_group_id("group/888001"), "888001");
    assert_eq!(canonical_group_id("0"), "");
    assert_eq!(canonical_group_id("g0"), "");
    assert_eq!(canonical_group_id("   "), "");

    assert_eq!(canonical_thread_id("group_888001", true), "888001");
    assert_eq!(canonical_thread_id("oneone/200002", false), "200002");
    assert_eq!(canonical_thread_id("u200002", false), "200002");

    assert_eq!(group_wire_id("888001"), "g888001");
    assert_eq!(group_wire_id("g888001"), "g888001");
    assert_eq!(group_wire_id("group_888001"), "g888001");
    assert_eq!(group_wire_id("group/888001"), "g888001");
    assert_eq!(group_wire_id("0"), "");
}

#[test]
fn sync2_group_partition_and_conv_normalize_to_bare_numeric_gid() {
    let empty = ZNoiseIdMap::default();
    for raw in ["900001", "g900001", "group_900001", "group/900001"] {
        assert_eq!(
            normalize_sync2_conv_id(raw, Some(ConvType::Group.as_u32()), &empty),
            Some(("900001".to_owned(), true)),
            "failed for conv_id={raw}"
        );
    }
    assert_eq!(
        parse_partition_conv_id("group/900001", &empty),
        Some(("900001".to_owned(), true))
    );
    assert_eq!(
        parse_partition_conv_id("group_900001", &empty),
        Some(("900001".to_owned(), true))
    );
    // Unresolved base32 globalNoisedId still drops safely.
    assert_eq!(
        parse_partition_conv_id("group/gK83N04RPFH5K6UOE4IMFHCRK2BJ0CBG0", &empty),
        None
    );

    let mut map = ZNoiseIdMap::default();
    map.insert_pair("g900001", "K83N04RPFH5K6UOE4IMFHCRK2BJ0CBG0");
    assert_eq!(
        parse_partition_conv_id("group/gK83N04RPFH5K6UOE4IMFHCRK2BJ0CBG0", &map),
        Some(("900001".to_owned(), true))
    );
}

#[test]
fn deduplicate_threads_merges_bare_and_prefixed_group_without_avatar() {
    let mut threads = vec![
        Thread {
            id: "888001".into(),
            name: "Nhóm DevOps".into(),
            is_group: true,
            preview: "Tin cũ".into(),
            avatar: Some("https://s120-ava-talk.zadn.vn/demo.jpg".into()),
            messages: vec![ChatMessage {
                id: "1001".into(),
                text: "Tin cũ".into(),
                ts: 1_733_200_000_000,
                ..Default::default()
            }],
            ..Default::default()
        },
        Thread {
            id: "g888001".into(),
            name: "Hội thoại g888001".into(),
            is_group: true,
            preview: "Tin đồng bộ mới".into(),
            avatar: None,
            messages: vec![ChatMessage {
                id: "1002".into(),
                text: "Tin đồng bộ mới".into(),
                ts: 1_733_200_010_000,
                ..Default::default()
            }],
            ..Default::default()
        },
    ];

    let mut auth = std::collections::HashSet::new();
    auth.insert("888001".to_owned());
    auth.insert("g888001".to_owned());
    deduplicate_threads(&mut threads, Some(&auth));

    assert_eq!(threads.len(), 1);
    assert_eq!(threads[0].id, "888001");
    assert_eq!(threads[0].name, "Nhóm DevOps");
    assert!(threads[0].avatar.is_some());
    assert_eq!(threads[0].messages.len(), 2);
}

#[test]
fn sqlite_v8_to_v9_migration_merges_duplicate_groups_and_is_idempotent() {
    let dir = tempdir().expect("create temp dir");
    let db_path = dir.path().join("dup_groups.db");
    let db_str = db_path.to_str().expect("utf-8 db path");

    {
        let conn = Connection::open(&db_path).expect("open raw sqlite");
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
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
                 startup_snapshot_json TEXT NOT NULL DEFAULT '',
                 cli_msg_id TEXT NOT NULL DEFAULT ''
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
             );
             CREATE TABLE backup_media (
                 msg_id TEXT PRIMARY KEY REFERENCES messages(msg_id) ON DELETE CASCADE,
                 data BLOB NOT NULL,
                 extension TEXT NOT NULL,
                 preview_data BLOB
             );
             CREATE TABLE backup_unknown_records (
                 msg_id TEXT PRIMARY KEY REFERENCES messages(msg_id) ON DELETE CASCADE,
                 payload TEXT NOT NULL
             );
             CREATE TABLE profile_owner (id INTEGER PRIMARY KEY CHECK(id=1), account_id TEXT NOT NULL);
             CREATE TABLE storage_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE thread_vanish (thread_id TEXT PRIMARY KEY, duration_sec INTEGER NOT NULL, started_at_sec INTEGER NOT NULL);
             CREATE TABLE group_notes (thread_id TEXT PRIMARY KEY, note TEXT NOT NULL DEFAULT '', updated_at INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE group_watch (thread_id TEXT NOT NULL, keyword TEXT NOT NULL, PRIMARY KEY (thread_id, keyword));
             CREATE TABLE saved_items (msg_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL DEFAULT '', note TEXT NOT NULL DEFAULT '', due_at INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE drafts (thread_id TEXT PRIMARY KEY, text TEXT NOT NULL DEFAULT '', reply_ref TEXT NOT NULL DEFAULT '', updated_at INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE message_reminders (id INTEGER PRIMARY KEY AUTOINCREMENT, thread_id TEXT NOT NULL DEFAULT '', msg_id TEXT NOT NULL DEFAULT '', due_at INTEGER NOT NULL DEFAULT 0, text_preview TEXT NOT NULL DEFAULT '', created_at INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE message_edits (msg_id TEXT NOT NULL, thread_id TEXT NOT NULL DEFAULT '', old_text TEXT NOT NULL DEFAULT '', edited_at INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (msg_id, edited_at));
             CREATE TABLE thread_scripts (id INTEGER PRIMARY KEY AUTOINCREMENT, thread_id TEXT NOT NULL DEFAULT '', name TEXT NOT NULL DEFAULT '', code TEXT NOT NULL DEFAULT '', trigger TEXT NOT NULL DEFAULT 'manual', trigger_arg TEXT NOT NULL DEFAULT '', enabled INTEGER NOT NULL DEFAULT 1, created_at INTEGER NOT NULL DEFAULT 0, updated_at INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE thread_data (thread_id TEXT NOT NULL DEFAULT '', key TEXT NOT NULL DEFAULT '', value_json TEXT NOT NULL DEFAULT '', updated_at INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (thread_id, key));
             CREATE TABLE thread_script_logs (id INTEGER PRIMARY KEY AUTOINCREMENT, thread_id TEXT NOT NULL DEFAULT '', name TEXT NOT NULL DEFAULT '', level TEXT NOT NULL DEFAULT 'info', msg TEXT NOT NULL DEFAULT '', ts INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE bridge_files (msg_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL DEFAULT '', path TEXT NOT NULL DEFAULT '', tg_file_id TEXT NOT NULL DEFAULT '', zalo_url TEXT NOT NULL DEFAULT '', bytes INTEGER NOT NULL DEFAULT 0, offset INTEGER NOT NULL DEFAULT 0, done INTEGER NOT NULL DEFAULT 0, last_access INTEGER NOT NULL DEFAULT 0);
             PRAGMA user_version = 8;",
        )
        .expect("seed v8 schema");

        // Duplicate pair 1: bare 888001 + prefixed g888001
        conn.execute(
            "INSERT INTO threads (thread_id, name, is_group, last_ts, last_read_msg_id)
             VALUES ('888001', 'Nhóm Sản Xuất', 1, 1000, 'm_old')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO threads (thread_id, name, is_group, last_ts, vanish_duration_sec, vanish_started_at_sec)
             VALUES ('g888001', 'Hội thoại g888001', 1, 2000, 3600, 1500)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages (msg_id, thread_id, sender_id, sender_name, text, msg_type, ts, is_outgoing, raw_json)
             VALUES ('m_old', '888001', '2001', 'An', 'Xin chào', 'chat.text', 1000, 0, '{}')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages (msg_id, thread_id, sender_id, sender_name, text, msg_type, ts, is_outgoing, raw_json)
             VALUES ('m_sync', 'g888001', '2002', 'Bình', 'Ảnh đính kèm', 'chat.photo', 2500, 0, '{}')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO backup_media (msg_id, data, extension) VALUES ('m_sync', X'FFD8FF', 'jpg')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO drafts (thread_id, text, reply_ref, updated_at) VALUES ('g888001', 'Nháp nhóm', '', 2000)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO group_notes (thread_id, note, updated_at) VALUES ('g888001', 'Ghi chú chung', 2100)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO group_watch (thread_id, keyword) VALUES ('888001', 'khẩn'), ('g888001', 'khẩn'), ('g888001', 'báo giá')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO saved_items (msg_id, thread_id, note, due_at, created_at) VALUES ('m_sync', 'g888001', 'Xem lại', 0, 2500)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO thread_vanish (thread_id, duration_sec, started_at_sec) VALUES ('g888001', 3600, 1500)",
            [],
        )
        .unwrap();

        // Duplicate pair 2: only g888002 existed (no bare row yet) + group_888003 + non-group 777001
        conn.execute(
            "INSERT INTO threads (thread_id, name, is_group, last_ts)
             VALUES ('g888002', 'Nhóm Mới', 1, 3000), ('group_888003', 'Nhóm Ba', 1, 4000), ('777001', 'Bạn Thân', 0, 5000)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages (msg_id, thread_id, sender_id, sender_name, text, msg_type, ts, is_outgoing, raw_json)
             VALUES ('m_g2', 'g888002', '2003', 'Chi', 'Hello G2', 'chat.text', 3000, 0, '{}')",
            [],
        )
        .unwrap();
    }

    let store = MessageStore::open(db_str).expect("open migrates v8 -> v9");
    let ver: i64 = store
        .conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert!(ver >= 9, "v8 must migrate through the v9 canonicalization, got {ver}");

    let g_rows: i64 = store
        .conn
        .query_row(
            "SELECT COUNT(*) FROM threads WHERE thread_id LIKE 'g%' OR thread_id LIKE 'group%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(g_rows, 0, "all prefixed numeric group threads must be normalized");

    let (name, is_grp, last_ts, v_dur): (String, i64, i64, i64) = store
        .conn
        .query_row(
            "SELECT name, is_group, last_ts, vanish_duration_sec FROM threads WHERE thread_id = '888001'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(name, "Nhóm Sản Xuất");
    assert_eq!(is_grp, 1);
    assert_eq!(last_ts, 2500);
    assert_eq!(v_dur, 3600);

    let msgs = store.messages_for("888001", 20).expect("load merged 888001");
    assert_eq!(msgs.len(), 2);
    let media_ext: String = store
        .conn
        .query_row(
            "SELECT extension FROM backup_media WHERE msg_id = 'm_sync'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(media_ext, "jpg");

    let draft_text: String = store
        .conn
        .query_row(
            "SELECT text FROM drafts WHERE thread_id = '888001'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(draft_text, "Nháp nhóm");

    let note_text: String = store
        .conn
        .query_row(
            "SELECT note FROM group_notes WHERE thread_id = '888001'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(note_text, "Ghi chú chung");

    let watch_cnt: i64 = store
        .conn
        .query_row(
            "SELECT COUNT(*) FROM group_watch WHERE thread_id = '888001'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(watch_cnt, 2);

    let saved_tid: String = store
        .conn
        .query_row(
            "SELECT thread_id FROM saved_items WHERE msg_id = 'm_sync'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(saved_tid, "888001");

    let g2_exists: i64 = store
        .conn
        .query_row(
            "SELECT COUNT(*) FROM threads WHERE thread_id = '888002' AND is_group = 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(g2_exists, 1);

    drop(store);
    let store_reopen = MessageStore::open(db_str).expect("reopen at v9 is idempotent");
    assert_eq!(store_reopen.count_messages("888001").unwrap(), 2);
    assert_eq!(store_reopen.count_messages("888002").unwrap(), 1);
    let dm_cnt: i64 = store_reopen
        .conn
        .query_row(
            "SELECT COUNT(*) FROM threads WHERE thread_id = '777001' AND is_group = 0",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(dm_cnt, 1);
}

#[test]
fn upsert_sync_batch_against_prefixed_group_writes_canonical_bare_gid() {
    let mut store = MessageStore::open(":memory:").expect("open memory store");
    store
        .upsert_thread(&StoredThread {
            thread_id: "999001".to_owned(),
            name: "Nhóm Kế Hoạch".to_owned(),
            is_group: true,
            last_ts: 1000,
            ..Default::default()
        })
        .unwrap();

    store
        .upsert_sync_batch(
            &[StoredThread {
                thread_id: "g999001".to_owned(),
                name: "Hội thoại g999001".to_owned(),
                is_group: true,
                last_ts: 2000,
                ..Default::default()
            }],
            &[StoredMessage {
                msg_id: "70001".to_owned(),
                thread_id: "g999001".to_owned(),
                sender_id: "2001".to_owned(),
                sender_name: "An".to_owned(),
                text: "Chốt lịch".to_owned(),
                msg_type: "chat.text".to_owned(),
                ts: 2000,
                is_outgoing: false,
                raw_json: "{}".to_owned(),
            }],
        )
        .unwrap();

    let total_threads: i64 = store
        .conn
        .query_row("SELECT COUNT(*) FROM threads", [], |r| r.get(0))
        .unwrap();
    assert_eq!(total_threads, 1);
    let (tid, name): (String, String) = store
        .conn
        .query_row("SELECT thread_id, name FROM threads LIMIT 1", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(tid, "999001");
    assert_eq!(name, "Nhóm Kế Hoạch");
    assert_eq!(store.count_messages("999001").unwrap(), 1);
}
