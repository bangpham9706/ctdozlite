//! Profile/avatar cache-key regressions.
//!
//! Deterministic cases for the pure avatar helpers in `zalo_rust::chat`:
//! the CDN filename key (`avatar_file_key`), the `time=` freshness token
//! (`avatar_url_time`) and the replacement decision (`should_replace_avatar`).

use zalo_rust::chat::{avatar_file_key, avatar_url_time, should_replace_avatar};

#[test]
fn avatar_file_key_lowercases_filename_and_strips_query_when_present() {
    let with_query = avatar_file_key(Some(
        "https://s120.zdn.vn/0123456789ABCDEF0123.jpg?time=111&key=abc",
    ));
    let without_query = avatar_file_key(Some("https://s160.zdn.vn/0123456789ABCDEF0123.jpg"));

    assert_eq!(with_query, without_query);
    assert_eq!(
        with_query.as_deref(),
        Some("0123456789abcdef0123.jpg"),
        "the cache key is the lowercased filename without its query string"
    );
    assert_eq!(
        avatar_file_key(Some("https://cdn.example/ABCDEF012345.png?time=1")).as_deref(),
        Some("abcdef012345.png")
    );
    assert_eq!(
        avatar_file_key(Some("https://cdn.example/ABCDEF012345.webp?time=1")).as_deref(),
        Some("abcdef012345.webp")
    );
}

#[test]
fn avatar_file_key_rejects_none_empty_short_and_unsupported_names() {
    assert_eq!(avatar_file_key(None), None);
    assert_eq!(avatar_file_key(Some("")), None);
    assert_eq!(avatar_file_key(Some("   ")), None);

    assert_eq!(avatar_file_key(Some("https://cdn.example/ab.jpg")), None);
    assert_eq!(
        avatar_file_key(Some("https://cdn.example/abcdefg.jpg")),
        None
    );
    assert_eq!(
        avatar_file_key(Some("https://cdn.example/abcdefgh.jpg")).as_deref(),
        Some("abcdefgh.jpg")
    );

    assert_eq!(
        avatar_file_key(Some("https://cdn.example/abcdefghijkl.gif?time=1")),
        None
    );
    assert_eq!(
        avatar_file_key(Some("https://cdn.example/abcdefghijkl.jpeg")),
        None
    );
    assert_eq!(avatar_file_key(Some("https://cdn.example/default")), None);
}

#[test]
fn avatar_url_time_returns_maximum_well_formed_time_token() {
    assert_eq!(avatar_url_time(None), 0);
    assert_eq!(avatar_url_time(Some("")), 0);
    assert_eq!(
        avatar_url_time(Some("https://cdn.example/abcdefghijkl.jpg")),
        0
    );
    assert_eq!(
        avatar_url_time(Some("https://cdn.example/abcdefghijkl.jpg?time=123")),
        123
    );

    assert_eq!(
        avatar_url_time(Some("https://cdn.example/a.jpg?time=111&key=x&time=222")),
        222
    );
    assert_eq!(
        avatar_url_time(Some("https://cdn.example/a.jpg?time=222&time=111")),
        222
    );

    assert_eq!(
        avatar_url_time(Some(
            "https://a.example/x.jpg?time=10;https://b.example/y.jpg?time=99"
        )),
        99
    );
    assert_eq!(
        avatar_url_time(Some(
            "https://a.example/x.jpg?time=99;https://b.example/y.jpg?time=10"
        )),
        99
    );
}

#[test]
fn avatar_url_time_ignores_malformed_time_tokens() {
    assert_eq!(
        avatar_url_time(Some("https://cdn.example/a.jpg?time=abc")),
        0
    );
    assert_eq!(avatar_url_time(Some("https://cdn.example/a.jpg?time=")), 0);
    assert_eq!(
        avatar_url_time(Some("https://cdn.example/a.jpg?time=-50")),
        0
    );
    assert_eq!(
        avatar_url_time(Some("https://cdn.example/a.jpg?key=999&other=888")),
        0
    );
    assert_eq!(
        avatar_url_time(Some("https://cdn.example/time=999/abcdefgh.jpg")),
        0
    );

    assert_eq!(
        avatar_url_time(Some("https://cdn.example/a.jpg?time=abc&time=42")),
        42
    );
    assert_eq!(
        avatar_url_time(Some("https://cdn.example/a.jpg?time=123abc")),
        123
    );
}

#[test]
fn should_replace_avatar_keeps_same_file_across_size_and_query_changes() {
    let current = "https://s120.zdn.vn/0123456789abcdef0123.jpg?time=100&key=old";
    let other_size = "https://s160.zdn.vn/0123456789abcdef0123.jpg?time=100&key=new";

    assert!(
        !should_replace_avatar(Some(current), Some(other_size)),
        "the same stable filename on another CDN size subdomain is the same avatar"
    );
    assert!(!should_replace_avatar(Some(current), Some(current)));
}

#[test]
fn should_replace_avatar_replaces_different_file_only_when_incoming_is_newer() {
    let current = "https://s120.zdn.vn/aaaaaaaaaaaaaaaaaaaa.jpg?time=100";
    let newer = "https://s160.zdn.vn/bbbbbbbbbbbbbbbbbbbb.jpg?time=200";
    let older = "https://s160.zdn.vn/bbbbbbbbbbbbbbbbbbbb.jpg?time=50";
    let same_time = "https://s160.zdn.vn/bbbbbbbbbbbbbbbbbbbb.jpg?time=100";

    assert!(should_replace_avatar(Some(current), Some(newer)));
    assert!(!should_replace_avatar(Some(current), Some(older)));
    assert!(!should_replace_avatar(Some(current), Some(same_time)));
}

#[test]
fn should_replace_avatar_never_replaces_with_empty_incoming() {
    let current = "https://s120.zdn.vn/aaaaaaaaaaaaaaaaaaaa.jpg?time=100";
    let incoming = "https://s160.zdn.vn/bbbbbbbbbbbbbbbbbbbb.jpg?time=200";

    assert!(!should_replace_avatar(Some(current), None));
    assert!(!should_replace_avatar(Some(current), Some("")));
    assert!(!should_replace_avatar(None, Some("")));

    assert!(should_replace_avatar(None, Some(incoming)));
    assert!(should_replace_avatar(Some(""), Some(incoming)));
    assert!(should_replace_avatar(Some("   "), Some(incoming)));
}

#[test]
fn should_replace_avatar_never_downgrades_composite_url_count() {
    let composite = "multi:A|https://s120.zdn.vn/aaaaaaaaaaaaaaaaaaaa.jpg?time=1;\
                     B|https://s120.zdn.vn/bbbbbbbbbbbbbbbbbbbb.jpg?time=1";
    let single_newer = "https://s160.zdn.vn/cccccccccccccccccccc.jpg?time=999999";

    assert!(
        !should_replace_avatar(Some(composite), Some(single_newer)),
        "a single photo never replaces a composite avatar"
    );
    assert!(should_replace_avatar(Some(single_newer), Some(composite)));
}
