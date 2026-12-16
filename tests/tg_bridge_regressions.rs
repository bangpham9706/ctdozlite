use zalo_rust::tg_bridge::{
    bridge_batch_advance, bridge_media_url_allowed, bridge_owner_is_configured,
    owner_gate_allows, sanitize_bridge_file_name, tg_owner_from_arg, BRIDGE_MEDIA_MAX_BYTES,
};

#[test]
fn owner_gate_allows_only_the_configured_owner() {
    assert!(owner_gate_allows(42, 42));
    assert!(!owner_gate_allows(0, 0));
    assert!(!owner_gate_allows(0, 42));
    assert!(!owner_gate_allows(42, 0));
    assert!(!owner_gate_allows(42, 43));
}

#[test]
fn owner_arg_absent_or_unparseable_is_not_configured() {
    assert_eq!(tg_owner_from_arg(None), 0);
    assert_eq!(tg_owner_from_arg(Some("")), 0);
    assert_eq!(tg_owner_from_arg(Some("abc")), 0);
    assert_eq!(tg_owner_from_arg(Some("0")), 0);
    assert_eq!(tg_owner_from_arg(Some("42")), 42);
    assert!(!bridge_owner_is_configured(tg_owner_from_arg(None)));
    assert!(!bridge_owner_is_configured(tg_owner_from_arg(Some("abc"))));
    assert!(bridge_owner_is_configured(tg_owner_from_arg(Some("42"))));
}

#[test]
fn sanitize_bridge_file_name_keeps_only_final_component() {
    let cases = [
        ("photo.jpg", "photo.jpg"),
        ("../evil.sh", "evil.sh"),
        ("../../etc/passwd", "passwd"),
        ("/absolute/path/file.png", "file.png"),
        ("a/b/c.txt", "c.txt"),
        ("..\\..\\win.exe", "win.exe"),
        ("folder/", "folder"),
        ("", "file.bin"),
        ("..", "file.bin"),
        (".", "file.bin"),
        ("/", "file.bin"),
    ];
    for (input, expected) in cases {
        assert_eq!(sanitize_bridge_file_name(input), expected, "{input}");
    }
}

#[test]
fn batch_advance_stops_at_first_failure() {
    let advance = bridge_batch_advance(
        &[(100, true), (101, true), (102, false), (103, true)],
        100,
    );
    assert_eq!(advance.confirmed_update_ids, vec![100, 101]);
    assert_eq!(advance.next_offset, 102);
}

#[test]
fn batch_advance_first_failure_persists_nothing_new() {
    let advance = bridge_batch_advance(&[(100, false)], 100);
    assert!(advance.confirmed_update_ids.is_empty());
    assert_eq!(advance.next_offset, 100);
}

#[test]
fn batch_advance_all_successful_advances_past_last() {
    let advance = bridge_batch_advance(&[(100, true), (101, true)], 100);
    assert_eq!(advance.confirmed_update_ids, vec![100, 101]);
    assert_eq!(advance.next_offset, 102);
    let empty = bridge_batch_advance(&[], 77);
    assert!(empty.confirmed_update_ids.is_empty());
    assert_eq!(empty.next_offset, 77);
}

#[test]
fn bridge_media_url_gate_rejects_private_literals() {
    assert!(!bridge_media_url_allowed("http://127.0.0.1/file.jpg"));
    assert!(!bridge_media_url_allowed("http://localhost/file.jpg"));
    assert!(!bridge_media_url_allowed("http://[::1]/file.jpg"));
    assert!(!bridge_media_url_allowed("http://10.0.0.5/file.jpg"));
    assert!(!bridge_media_url_allowed("file:///etc/passwd"));
    assert!(bridge_media_url_allowed("https://cdn.example.com/a.jpg"));
}

#[test]
fn bridge_media_cap_is_the_shared_forward_photo_bound() {
    assert_eq!(BRIDGE_MEDIA_MAX_BYTES, 32 * 1024 * 1024);
}
