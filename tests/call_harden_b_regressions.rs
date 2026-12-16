use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use zalo_rust::call::{
    should_start_media_on_first_connect, unanswered_caller_expired, zrtp_reply_accepted,
    zrtp_ret_call_matches, UNANSWERED_CALL_TIMEOUT_SECS,
};
use zalo_rust::media::{
    admit_room_partner, keyframe_restart_allowed, parse_room_update_partners, relay_peer_matches,
    request_keyframe_restart, resolve_relay_peer_addrs, should_adopt_sr_video_ssrc,
    KEYFRAME_RESTART_MIN_INTERVAL, ROOM_PARTNERS_MAX,
};

fn addr(s: &str) -> SocketAddr {
    s.parse().expect("test addr")
}

#[test]
fn relay_source_matches_only_expected_socket_addr() {
    let expected = vec![addr("203.0.113.7:4200"), addr("203.0.113.8:4200")];
    assert!(relay_peer_matches(&expected, addr("203.0.113.7:4200")));
    assert!(relay_peer_matches(&expected, addr("203.0.113.8:4200")));
    assert!(!relay_peer_matches(&expected, addr("203.0.113.9:4200")));
    assert!(!relay_peer_matches(&expected, addr("203.0.113.7:9999")));
    assert!(!relay_peer_matches(&[], addr("203.0.113.7:4200")));
}

#[test]
fn resolve_relay_peer_addrs_dedupes_rtp_and_rtcp_literals() {
    let resolved = resolve_relay_peer_addrs("203.0.113.7:4200", "203.0.113.7:4200");
    assert_eq!(resolved, vec![addr("203.0.113.7:4200")]);
    let resolved = resolve_relay_peer_addrs("203.0.113.7:4200", "203.0.113.8:4300");
    assert_eq!(resolved.len(), 2);
    assert!(relay_peer_matches(&resolved, addr("203.0.113.8:4300")));
    assert!(resolve_relay_peer_addrs("", "").is_empty());
}

#[test]
fn zrtp_ret_call_match_requires_exact_call_id() {
    assert!(zrtp_ret_call_matches(12345, 12345));
    assert!(!zrtp_ret_call_matches(12345, 54321));
    assert!(!zrtp_ret_call_matches(0, 12345));
}

#[test]
fn zrtp_reply_accepted_requires_relay_source_and_call_id() {
    let expected = vec![addr("203.0.113.7:4200")];
    assert!(zrtp_reply_accepted(
        addr("203.0.113.7:4200"),
        &expected,
        777,
        777
    ));
    assert!(!zrtp_reply_accepted(
        addr("198.51.100.9:4200"),
        &expected,
        777,
        777
    ));
    assert!(!zrtp_reply_accepted(
        addr("203.0.113.7:4200"),
        &expected,
        888,
        777
    ));
    assert!(!zrtp_reply_accepted(
        addr("198.51.100.9:4200"),
        &expected,
        888,
        777
    ));
}

fn room_update_pkt(ids: &[u32], res: i32) -> Vec<u8> {
    let mut pkt = vec![0u8; 25];
    pkt[0] = 0x02;
    pkt[1] = 0x7E;
    pkt[18..20].copy_from_slice(&0x0032u16.to_le_bytes());
    pkt[21..25].copy_from_slice(&res.to_le_bytes());
    for id in ids {
        pkt.extend_from_slice(&id.to_le_bytes());
    }
    pkt
}

#[test]
fn room_update_parser_reads_trailing_ids_and_rejects_non_updates() {
    let pkt = room_update_pkt(&[111, 222, 0, 333], 0);
    assert_eq!(
        parse_room_update_partners(&pkt),
        Some(vec![111, 222, 0, 333])
    );
    assert_eq!(parse_room_update_partners(&room_update_pkt(&[1], 5)), None);
    let mut wrong_cmd = room_update_pkt(&[1], 0);
    wrong_cmd[18] = 0x20;
    assert_eq!(parse_room_update_partners(&wrong_cmd), None);
    assert_eq!(parse_room_update_partners(&[0x02, 0x7E]), None);
    let mut partial = room_update_pkt(&[42], 0);
    partial.push(0xAB);
    assert_eq!(parse_room_update_partners(&partial), Some(vec![42]));
}

#[test]
fn room_partner_admit_enforces_cap_zero_self_and_duplicates() {
    let mut partners: Vec<u32> = Vec::new();
    assert!(admit_room_partner(&mut partners, 10, 99));
    assert!(!admit_room_partner(&mut partners, 10, 99));
    assert!(!admit_room_partner(&mut partners, 0, 99));
    assert!(!admit_room_partner(&mut partners, 99, 99));
    for uid in 100..100 + ROOM_PARTNERS_MAX as u32 {
        admit_room_partner(&mut partners, uid, 99);
    }
    assert_eq!(partners.len(), ROOM_PARTNERS_MAX);
    assert!(!admit_room_partner(&mut partners, 999_999, 99));
    assert_eq!(partners.len(), ROOM_PARTNERS_MAX);
}

#[test]
fn sr_video_ssrc_adoption_only_before_established() {
    assert!(should_adopt_sr_video_ssrc(0, 0xAABB_CCDD));
    assert!(!should_adopt_sr_video_ssrc(0x1122_3344, 0xAABB_CCDD));
    assert!(!should_adopt_sr_video_ssrc(0, 0));
}

#[test]
fn keyframe_restart_interval_suppresses_burst_and_allows_after_window() {
    let t0 = Instant::now();
    assert!(keyframe_restart_allowed(None, t0));
    assert!(!keyframe_restart_allowed(
        Some(t0),
        t0 + Duration::from_millis(30)
    ));
    assert!(!keyframe_restart_allowed(
        Some(t0),
        t0 + KEYFRAME_RESTART_MIN_INTERVAL - Duration::from_millis(1)
    ));
    assert!(keyframe_restart_allowed(
        Some(t0),
        t0 + KEYFRAME_RESTART_MIN_INTERVAL
    ));
    assert!(keyframe_restart_allowed(
        Some(t0),
        t0 + KEYFRAME_RESTART_MIN_INTERVAL + Duration::from_secs(2)
    ));
}

#[test]
fn request_keyframe_restart_gates_repeated_network_requests() {
    let want = AtomicBool::new(false);
    let mut last: Option<Instant> = None;
    let t0 = Instant::now();
    assert!(request_keyframe_restart(&want, &mut last, t0));
    assert!(want.load(Ordering::Relaxed));
    want.store(false, Ordering::Relaxed);
    assert!(!request_keyframe_restart(
        &want,
        &mut last,
        t0 + Duration::from_millis(30)
    ));
    assert!(!want.load(Ordering::Relaxed));
    assert!(request_keyframe_restart(
        &want,
        &mut last,
        t0 + KEYFRAME_RESTART_MIN_INTERVAL
    ));
    assert!(want.load(Ordering::Relaxed));
}

#[test]
fn sfu_media_starts_only_on_first_connect_without_handle() {
    assert!(should_start_media_on_first_connect(false, false));
    assert!(!should_start_media_on_first_connect(false, true));
    assert!(!should_start_media_on_first_connect(true, false));
    assert!(!should_start_media_on_first_connect(true, true));
}

#[test]
fn unanswered_caller_timeout_mirrors_mesh_condition() {
    assert_eq!(UNANSWERED_CALL_TIMEOUT_SECS, 60);
    assert!(unanswered_caller_expired(true, true, false));
    assert!(!unanswered_caller_expired(true, true, true));
    assert!(!unanswered_caller_expired(true, false, false));
    assert!(!unanswered_caller_expired(false, true, false));
}
