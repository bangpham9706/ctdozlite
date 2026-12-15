//! FTS5 message search: index sync, migration, completeness fallback and Vietnamese folding.

use zalo_rust::store::{MessageStore, StoredMessage};

fn message(msg_id: &str, sender_name: &str, text: &str, ts: i64) -> StoredMessage {
    StoredMessage {
        msg_id: msg_id.to_string(),
        thread_id: "thread-1".to_string(),
        sender_id: "sender-1".to_string(),
        sender_name: sender_name.to_string(),
        text: text.to_string(),
        msg_type: "chat.text".to_string(),
        ts,
        is_outgoing: false,
        raw_json: "{}".to_string(),
    }
}

fn ids(messages: Vec<StoredMessage>) -> Vec<String> {
    messages.into_iter().map(|m| m.msg_id).collect()
}

fn corpus() -> Vec<StoredMessage> {
    vec![
        message("m1", "Nguyễn Văn An", "Đẹp quá trời ơi", 1000),
        message("m2", "Trần Thị Bích", "dep qua troi oi", 2000),
        message("m3", "Nguyen Van An", "Xin chào buổi sáng", 3000),
        message("m4", "Lê Đức", "substring ở giữa", 4000),
        message("m5", "Lê Đức", "hello world", 5000),
        message("m6", "Phạm", "banana", 6000),
        message("m7", "Phạm", "hảo hảo", 7000),
        message("m8", "Phạm", "chao", 8000),
        message("m9", "Phạm", "thoáng", 9000),
    ]
}

fn store_with(messages: &[StoredMessage]) -> MessageStore {
    let mut store = MessageStore::open(":memory:").unwrap();
    for m in messages {
        store.upsert_message(m).unwrap();
    }
    store
}

/// Vietnamese letter groups: every variant folds to the base character.
///
/// Written out independently of the store's own folding table so a change in
/// production cannot silently change the oracle too.
const VN_GROUPS: &[(&str, char)] = &[
    ("aàáạảãâầấậẩẫăằắặẳẵ", 'a'),
    ("eèéẹẻẽêềếệểễ", 'e'),
    ("iìíịỉĩ", 'i'),
    ("oòóọỏõôồốộổỗơờớợởỡ", 'o'),
    ("uùúụủũưừứựửữ", 'u'),
    ("yỳýỵỷỹ", 'y'),
    ("dđ", 'd'),
];

fn reference_fold(input: &str) -> String {
    input
        .chars()
        .flat_map(char::to_lowercase)
        .map(|c| {
            VN_GROUPS
                .iter()
                .find_map(|(variants, base)| variants.contains(c).then_some(*base))
                .unwrap_or(c)
        })
        .collect()
}

/// Independent plain reference: fold both sides, then a plain substring check
/// (the semantics of `LIKE '%query%'` on folded text), newest first.
fn reference_search(corpus: &[StoredMessage], query: &str, limit: usize) -> Vec<String> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let needle = reference_fold(trimmed);
    let mut hits: Vec<(i64, String)> = corpus
        .iter()
        .filter(|m| {
            reference_fold(&m.text).contains(&needle)
                || reference_fold(&m.sender_name).contains(&needle)
        })
        .map(|m| (m.ts, m.msg_id.clone()))
        .collect();
    hits.sort_by(|a, b| b.0.cmp(&a.0));
    hits.truncate(limit);
    hits.into_iter().map(|(_, id)| id).collect()
}

#[test]
fn normal_token_query_uses_fts_and_short_or_midword_uses_like() {
    let store = store_with(&[message("m1", "Sender", "xin chào thế giới", 1000)]);

    let fts_plan = store.explain_search_messages("xin").unwrap();
    assert!(
        fts_plan.iter().any(|line| line.contains("messages_fts")),
        "normal token query should drive the FTS5 table: {fts_plan:?}"
    );

    let short_plan = store.explain_search_messages("xi").unwrap();
    assert!(
        short_plan.iter().all(|line| !line.contains("messages_fts")),
        "1-2 char query must stay on the LIKE path: {short_plan:?}"
    );
    assert!(
        short_plan.iter().any(|line| line.contains("messages")),
        "LIKE fallback should scan messages: {short_plan:?}"
    );

    let midword_plan = store.explain_search_messages("hao").unwrap();
    assert!(
        midword_plan.iter().all(|line| !line.contains("messages_fts")),
        "mid-word query with no token prefix must stay on the LIKE path: {midword_plan:?}"
    );

    assert!(store.explain_search_messages("   ").unwrap().is_empty());
}

#[test]
fn prefix_fts_hit_does_not_drop_midword_like_hits() {
    let corpus = [
        message("m1", "S", "hảo hảo", 2000),
        message("m2", "S", "chao", 1000),
        message("m3", "S", "thoáng", 3000),
        message("m4", "S", "hoa hồng", 4000),
    ];
    let store = store_with(&corpus);
    // "hao" is a token prefix in m1 (FTS) and a mid-word substring in "chao" (LIKE only).
    assert_eq!(ids(store.search_messages("hao", 10).unwrap()), ["m1", "m2"]);
    // "hoa" is a token prefix in m4 (FTS) and a mid-word substring in "thoáng" (LIKE only).
    assert_eq!(ids(store.search_messages("hoa", 10).unwrap()), ["m4", "m3"]);
}

#[test]
fn vietnamese_folding_parity_matches_reference_scan() {
    let corpus = corpus();
    let store = store_with(&corpus);
    let queries = [
        "dep", "đẹp", "ĐẸP", "nguyen", "nguyễn", "an", "chao", "chào", "sang", "sáng",
        "ubstr", "bstr", "he", "o", "ban", "xyz", "dep qua", "Đức", "duc", "buổi",
        "hao", "hoa", "thoang",
    ];
    for query in queries {
        let got = ids(store.search_messages(query, 25).unwrap());
        let want = reference_search(&corpus, query, 25);
        assert_eq!(got, want, "query {query:?}");
    }
}

#[test]
fn search_limit_is_respected() {
    let store = store_with(&corpus());
    assert_eq!(store.search_messages("o", 2).unwrap().len(), 2);
    assert_eq!(store.search_messages("dep", 1).unwrap().len(), 1);
    assert!(store.search_messages("", 10).unwrap().is_empty());
}

#[test]
fn triggers_keep_index_in_sync_on_insert_update_delete() {
    let mut store = MessageStore::open(":memory:").unwrap();
    store
        .upsert_message(&message("m1", "Sender", "banana split", 1000))
        .unwrap();
    assert_eq!(ids(store.search_messages("banana", 10).unwrap()), ["m1"]);

    store
        .conn
        .execute("UPDATE messages SET text = 'cherry pie' WHERE msg_id = 'm1'", [])
        .unwrap();
    assert!(ids(store.search_messages("banana", 10).unwrap()).is_empty());
    assert_eq!(ids(store.search_messages("cherry", 10).unwrap()), ["m1"]);

    store
        .conn
        .execute("UPDATE messages SET sender_name = 'Mai' WHERE msg_id = 'm1'", [])
        .unwrap();
    assert_eq!(ids(store.search_messages("mai", 10).unwrap()), ["m1"]);

    store.delete_thread("thread-1").unwrap();
    assert!(ids(store.search_messages("cherry", 10).unwrap()).is_empty());
    assert!(ids(store.search_messages("mai", 10).unwrap()).is_empty());
}

#[test]
fn migration_from_pre_fts5_database_preserves_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE messages (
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
            INSERT INTO messages (msg_id, thread_id, sender_id, sender_name, text, msg_type, ts, is_outgoing, raw_json)
            VALUES ('old-1', 't1', 's1', 'Nguyễn Văn An', 'Đẹp quá trời', 'chat.text', 1000, 0, '{}'),
                   ('old-2', 't1', 's2', 'Tran', 'plain message', 'chat.text', 2000, 0, '{}');
            PRAGMA user_version = 8;",
        )
        .unwrap();
    }

    let store = MessageStore::open(path.to_str().unwrap()).unwrap();
    let count: i64 = store
        .conn
        .query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 2);
    let version: i64 = store
        .conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert!(version > 8, "pre-FTS5 database should migrate forward, got {version}");

    assert_eq!(ids(store.search_messages("dep", 10).unwrap()), ["old-1"]);
    assert_eq!(ids(store.search_messages("đẹp", 10).unwrap()), ["old-1"]);
    assert_eq!(ids(store.search_messages("plain", 10).unwrap()), ["old-2"]);
    let plan = store.explain_search_messages("plain").unwrap();
    assert!(
        plan.iter().any(|line| line.contains("messages_fts")),
        "migrated database should answer through FTS5: {plan:?}"
    );
}

#[test]
fn advanced_search_uses_fts_for_words_and_keeps_operators() {
    let store = store_with(&corpus());
    let words_only = zalo_rust::store::parse_search_query("dep");
    assert_eq!(
        ids(store.search_messages_advanced(&words_only, 10).unwrap()),
        ["m2", "m1"]
    );

    let with_operator = zalo_rust::store::parse_search_query("dep from:an");
    assert_eq!(
        ids(store.search_messages_advanced(&with_operator, 10).unwrap()),
        ["m1"]
    );

    let accented = zalo_rust::store::parse_search_query("đẹp");
    assert_eq!(
        ids(store.search_messages_advanced(&accented, 10).unwrap()),
        ["m2", "m1"]
    );
}

/// An FTS token-prefix hit must not hide mid-word folded hits on the advanced path.
#[test]
fn advanced_midword_hit_survives_when_prefix_token_exists() {
    let corpus = [
        message("m1", "An Nguyen", "Xin chào bạn", 1000),
        message("m2", "Pham Van", "hảo hảo", 2000),
        message("m3", "An Nguyen", "không liên quan", 3000),
    ];
    let store = store_with(&corpus);
    let query = zalo_rust::store::parse_search_query("hao");
    assert_eq!(
        ids(store.search_messages_advanced(&query, 10).unwrap()),
        ["m2", "m1"]
    );
}

/// Without any FTS prefix token, accented mid-word queries still match folded text.
#[test]
fn advanced_accented_midword_matches_via_folded_fallback() {
    let corpus = [
        message("m1", "S", "chao buoi sang", 1000),
        message("m2", "S", "hoàn toàn khác", 2000),
    ];
    let store = store_with(&corpus);
    let accented = zalo_rust::store::parse_search_query("hào");
    assert_eq!(
        ids(store.search_messages_advanced(&accented, 10).unwrap()),
        ["m1"]
    );
    let plain = zalo_rust::store::parse_search_query("hao");
    assert_eq!(
        ids(store.search_messages_advanced(&plain, 10).unwrap()),
        ["m1"]
    );
}

/// The FTS/LIKE union applies inside the filtered set, not across all senders.
#[test]
fn advanced_midword_union_respects_from_filter() {
    let corpus = [
        message("m1", "An Nguyen", "Xin chào bạn", 1000),
        message("m2", "Pham Vo", "hảo hảo", 2000),
    ];
    let store = store_with(&corpus);
    let query = zalo_rust::store::parse_search_query("hao from:an");
    assert_eq!(
        ids(store.search_messages_advanced(&query, 10).unwrap()),
        ["m1"]
    );
}
