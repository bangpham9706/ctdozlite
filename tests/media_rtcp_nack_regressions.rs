use zalo_rust::media::{
    build_audio_rtcp_sr_sdes, build_rtp_packet_with_twcc, extract_rtp_opus_payload,
    extract_rtp_twcc_seq, parse_rtcp_nack_seqs, AudioNackCache, RxStats, TwccFeedbackTracker,
    AUDIO_NACK_CACHE_SIZE, AUDIO_NACK_RESEND_COOLDOWN_MS, SAMPLE_RATE, VIDEO_NACK_CACHE_SIZE,
    VIDEO_NACK_RESEND_COOLDOWN_MS,
};
use zalo_rust::call::parse_rtcp_twcc_feedback;
use zalo_rust::voip_log::{describe_rtcp, parse_rtp};

#[test]
fn audio_rtcp_sr_sdes_matches_wire_layout_and_roundtrips_with_voip_log() {
    let ssrc = 0x19F5_F925;
    let ntp = (0xEEC7_71CA, 0x6C57_6CCE);
    let rtp_ts = 16_000;
    let packets = 50;
    let octets = 1_850;

    let empty = build_audio_rtcp_sr_sdes(ssrc, ntp, rtp_ts, packets, octets, None);
    assert_eq!(empty.len(), 40);
    assert_eq!(empty[0], 0x80);
    assert_eq!(empty[1], 200);
    assert_eq!(u16::from_be_bytes([empty[2], empty[3]]), 6);
    assert_eq!(
        u32::from_be_bytes([empty[4], empty[5], empty[6], empty[7]]),
        ssrc
    );
    assert_eq!(
        u32::from_be_bytes([empty[8], empty[9], empty[10], empty[11]]),
        ntp.0
    );
    assert_eq!(
        u32::from_be_bytes([empty[12], empty[13], empty[14], empty[15]]),
        ntp.1
    );
    assert_eq!(
        u32::from_be_bytes([empty[16], empty[17], empty[18], empty[19]]),
        rtp_ts
    );
    assert_eq!(
        u32::from_be_bytes([empty[20], empty[21], empty[22], empty[23]]),
        packets
    );
    assert_eq!(
        u32::from_be_bytes([empty[24], empty[25], empty[26], empty[27]]),
        octets
    );
    assert_eq!(empty[28], 0x81);
    assert_eq!(empty[29], 202);
    assert_eq!(u16::from_be_bytes([empty[30], empty[31]]), 2);

    let (desc_empty, kf_empty) = describe_rtcp(&empty);
    assert!(!kf_empty);
    assert!(desc_empty.contains("SR(pt=200,fmt=0,len=28,ssrc=0x19f5f925)"));
    assert!(desc_empty.contains("SDES(pt=202,fmt=1,len=12,ssrc=0x19f5f925)"));

    let mut rx = RxStats::new(SAMPLE_RATE);
    assert!(!rx.update_at(100, 320, 20));
    assert!(!rx.update_at(101, 640, 60));
    let blk = rx
        .block(0x0F57_B003, 0x71CA_6C57, 1234)
        .expect("report block");

    let with_blk = build_audio_rtcp_sr_sdes(ssrc, ntp, rtp_ts, packets, octets, Some(blk));
    assert_eq!(with_blk.len(), 64);
    assert_eq!(with_blk[0], 0x81);
    assert_eq!(with_blk[1], 200);
    assert_eq!(u16::from_be_bytes([with_blk[2], with_blk[3]]), 12);
    assert_eq!(with_blk[52], 0x81);
    assert_eq!(with_blk[53], 202);

    let (desc_blk, kf_blk) = describe_rtcp(&with_blk);
    assert!(!kf_blk);
    assert!(desc_blk
        .contains("blk[ssrc=0x0f57b003,fl=0,lost=0,hi=101,jit=20,lsr=0x71ca6c57,dlsr=1234]"));
    assert!(desc_blk.contains("SDES(pt=202,fmt=1,len=12,ssrc=0x19f5f925)"));
}

#[test]
fn rx_stats_computes_rfc3550_interarrival_jitter_and_loss() {
    let mut steady = RxStats::new(SAMPLE_RATE);
    for i in 0..10u32 {
        assert!(!steady.update_at(10 + i as u16, i * 320, (i as u64) * 20));
    }
    let steady_blk = steady.block(0x1111_2222, 0, 0).expect("steady block");
    assert_eq!(steady_blk[4], 0);
    assert_eq!(
        u32::from_be_bytes([
            steady_blk[12],
            steady_blk[13],
            steady_blk[14],
            steady_blk[15]
        ]),
        0
    );

    let mut jittery = RxStats::new(SAMPLE_RATE);
    assert!(!jittery.update_at(65534, 0, 0));
    assert!(!jittery.update_at(65535, 320, 45));
    assert!(jittery.update_at(1, 960, 50));
    assert!(!jittery.update_at(2, 1280, 95));

    let blk = jittery
        .block(0x0F57_B003, 0xAABB_CCDD, 42)
        .expect("jittery block");
    assert_eq!(blk[4], 51);
    let lost_total = u32::from_be_bytes([0, blk[5], blk[6], blk[7]]);
    assert_eq!(lost_total, 1);
    let hi = u32::from_be_bytes([blk[8], blk[9], blk[10], blk[11]]);
    assert_eq!(hi, (1 << 16) | 2);
    let jit = u32::from_be_bytes([blk[12], blk[13], blk[14], blk[15]]);
    assert!(jit > 0, "expected non-zero RFC 3550 jitter, got {jit}");
}

#[test]
fn parse_rtcp_nack_extracts_pid_and_blp_from_compound_sr_sdes_nack() {
    let our_ssrc = 0x19F5_F925u32;
    let peer_ssrc = 0x0F57_B003u32;

    let mut compound = build_audio_rtcp_sr_sdes(
        peer_ssrc,
        (0xEEC7_71D5, 0x710E_BAAE),
        731_936,
        660,
        15_657,
        None,
    );

    compound.extend_from_slice(&[0x81, 205, 0, 4]);
    compound.extend_from_slice(&peer_ssrc.to_be_bytes());
    compound.extend_from_slice(&our_ssrc.to_be_bytes());
    compound.extend_from_slice(&65535u16.to_be_bytes());
    compound.extend_from_slice(&0b0000_0000_0000_0101u16.to_be_bytes());
    compound.extend_from_slice(&40u16.to_be_bytes());
    compound.extend_from_slice(&0b0000_0000_0000_1010u16.to_be_bytes());

    let (desc, kf) = describe_rtcp(&compound);
    assert!(!kf);
    assert!(desc.contains("RTPFB/NACK(pt=205,fmt=1"));

    assert_eq!(
        parse_rtcp_nack_seqs(&compound, our_ssrc),
        vec![65535, 0, 2, 40, 42, 44]
    );
    assert_eq!(
        parse_rtcp_nack_seqs(&compound, 0),
        vec![65535, 0, 2, 40, 42, 44]
    );
    assert!(parse_rtcp_nack_seqs(&compound, 0xDEAD_BEEF).is_empty());
}

#[test]
fn audio_nack_cache_retrieves_recent_packets_and_enforces_cooldown_and_wrap() {
    let mut cache = AudioNackCache::new();
    for s in 0u16..150u16 {
        let mut wire = vec![0x03, 1, 2, 3, 4];
        wire.extend_from_slice(&s.to_be_bytes());
        cache.insert(s, wire);
    }

    assert!(cache
        .take_for_resend(0, 1_000, AUDIO_NACK_RESEND_COOLDOWN_MS)
        .is_none());
    assert!(cache
        .take_for_resend(21, 1_000, AUDIO_NACK_RESEND_COOLDOWN_MS)
        .is_none());

    let recent_seq = (150usize - AUDIO_NACK_CACHE_SIZE + 5) as u16;
    let first = cache
        .take_for_resend(recent_seq, 1_000, AUDIO_NACK_RESEND_COOLDOWN_MS)
        .expect("recent cached packet");
    assert_eq!(u16::from_be_bytes([first[5], first[6]]), recent_seq);

    assert!(cache
        .take_for_resend(
            recent_seq,
            1_000 + AUDIO_NACK_RESEND_COOLDOWN_MS - 1,
            AUDIO_NACK_RESEND_COOLDOWN_MS
        )
        .is_none());

    let second = cache
        .take_for_resend(
            recent_seq,
            1_000 + AUDIO_NACK_RESEND_COOLDOWN_MS,
            AUDIO_NACK_RESEND_COOLDOWN_MS,
        )
        .expect("resend after cooldown");
    assert_eq!(u16::from_be_bytes([second[5], second[6]]), recent_seq);
}

#[test]
fn twcc_rtp_header_extension_roundtrips_with_opus_and_voip_log_parsers() {
    let opus_payload = [0x48u8, 0x8E, 0xA3, 0x2D, 0xEF, 0x82, 0x4E, 0xD2];
    let rtp = build_rtp_packet_with_twcc(112, true, 42, 13_440, 0x19F5_F925, 0x12AB, &opus_payload);

    assert_eq!(rtp.len(), 20 + opus_payload.len());
    assert_eq!(rtp[0], 0x90);
    assert_eq!(rtp[1], 0x80 | 112);
    assert_eq!(
        &rtp[12..20],
        &[0xBE, 0xDE, 0x00, 0x01, 0x51, 0x12, 0xAB, 0x00]
    );

    assert_eq!(extract_rtp_twcc_seq(&rtp), Some(0x12AB));
    assert_eq!(
        extract_rtp_opus_payload(&rtp),
        Some(opus_payload.as_slice())
    );

    let parsed = parse_rtp(&rtp).expect("parse_rtp");
    assert!(parsed.ext);
    assert!(parsed.marker);
    assert_eq!(parsed.pt, 112);
    assert_eq!(parsed.seq, 42);
    assert_eq!(parsed.ts, 13_440);
    assert_eq!(parsed.ssrc, 0x19F5_F925);
    assert_eq!(parsed.payload_off, 20);
    assert_eq!(parsed.payload_len, opus_payload.len());
}

#[test]
fn twcc_feedback_tracker_builds_valid_rfc_pt205_fmt15_with_losses_deltas_and_wrap() {
    let mut tracker = TwccFeedbackTracker::new();
    tracker.record(0xFFFE, 64_000);
    tracker.record(0xFFFF, 84_000);
    tracker.record(0x0001, 204_000);

    assert!(tracker.has_pending());
    let fb = tracker
        .build_feedback(0x19F5_F925, 0x0F57_B003)
        .expect("twcc feedback");
    assert!(!tracker.has_pending());

    assert_eq!(fb.len() % 4, 0);
    assert_eq!(fb[0] & 0xC0, 0x80);
    assert_eq!(fb[0] & 0x1F, 15);
    assert_eq!(fb[1], 205);
    let len_words = u16::from_be_bytes([fb[2], fb[3]]) as usize;
    assert_eq!((len_words + 1) * 4, fb.len());
    assert_eq!(u16::from_be_bytes([fb[12], fb[13]]), 0xFFFE);
    assert_eq!(u16::from_be_bytes([fb[14], fb[15]]), 4);
    assert_eq!(fb[19], 0);

    let chunk = u16::from_be_bytes([fb[20], fb[21]]);
    assert_eq!(chunk & 0xC000, 0xC000);
    assert_eq!((chunk >> 12) & 0x03, 1);
    assert_eq!((chunk >> 10) & 0x03, 1);
    assert_eq!((chunk >> 8) & 0x03, 0);
    assert_eq!((chunk >> 6) & 0x03, 2);

    let (desc, kf) = describe_rtcp(&fb);
    assert!(!kf);
    assert!(desc.starts_with("RTPFB/TWCC(pt=205,fmt=15"));

    tracker.record(0x0002, 224_000);
    let fb2 = tracker
        .build_feedback(0x19F5_F925, 0x0F57_B003)
        .expect("second twcc feedback");
    assert_eq!(fb2[19], 1);
}

/// Expected totals and losses are derived from the recorded and omitted sequence sets themselves: received packets are exactly the recorded ones, and every other sequence number inside the reported span is lost.
#[test]
fn twcc_sender_feedback_parses_back_to_the_recorded_lost_set() {
    let mut tracker = TwccFeedbackTracker::new();
    tracker.record(0xFFFE, 64_000);
    tracker.record(0xFFFF, 84_000);
    tracker.record(0x0001, 204_000);
    let fb = tracker
        .build_feedback(0x19F5_F925, 0x0F57_B003)
        .expect("twcc feedback");
    let summary = parse_rtcp_twcc_feedback(&fb).expect("parsed twcc feedback");
    assert_eq!(summary.base_seq, 0xFFFE);
    assert_eq!(summary.total, 4);
    assert_eq!(summary.lost, 1);

    let mut wide_tracker = TwccFeedbackTracker::new();
    for seq in 100u16..=120 {
        if seq == 105 || seq == 118 {
            continue;
        }
        wide_tracker.record(seq, 64_000 + u64::from(seq - 100) * 20_000);
    }
    let wide_fb = wide_tracker
        .build_feedback(0x19F5_F925, 0x0F57_B003)
        .expect("wide twcc feedback");
    let wide_summary = parse_rtcp_twcc_feedback(&wide_fb).expect("parsed wide twcc feedback");
    assert_eq!(wide_summary.base_seq, 100);
    assert_eq!(wide_summary.total, 21);
    assert_eq!(wide_summary.lost, 2);
}

#[test]
fn video_nack_cache_supports_256_slot_window_and_cooldown() {
    let mut cache = AudioNackCache::with_capacity(VIDEO_NACK_CACHE_SIZE);
    assert_eq!(cache.capacity(), 256);
    for s in 0u16..280u16 {
        let mut wire = vec![0x0D, 1, 2, 3, 4];
        wire.extend_from_slice(&s.to_be_bytes());
        cache.insert(s, wire);
    }

    assert!(cache
        .take_for_resend(0, 2_000, VIDEO_NACK_RESEND_COOLDOWN_MS)
        .is_none());
    assert!(cache
        .take_for_resend(23, 2_000, VIDEO_NACK_RESEND_COOLDOWN_MS)
        .is_none());

    let recent_seq = (280usize - VIDEO_NACK_CACHE_SIZE + 10) as u16;
    let first = cache
        .take_for_resend(recent_seq, 2_000, VIDEO_NACK_RESEND_COOLDOWN_MS)
        .expect("recent cached video packet");
    assert_eq!(first[0], 0x0D);
    assert_eq!(u16::from_be_bytes([first[5], first[6]]), recent_seq);

    assert!(cache
        .take_for_resend(
            recent_seq,
            2_000 + VIDEO_NACK_RESEND_COOLDOWN_MS - 1,
            VIDEO_NACK_RESEND_COOLDOWN_MS,
        )
        .is_none());

    let second = cache
        .take_for_resend(
            recent_seq,
            2_000 + VIDEO_NACK_RESEND_COOLDOWN_MS,
            VIDEO_NACK_RESEND_COOLDOWN_MS,
        )
        .expect("video resend after cooldown");
    assert_eq!(u16::from_be_bytes([second[5], second[6]]), recent_seq);
}
