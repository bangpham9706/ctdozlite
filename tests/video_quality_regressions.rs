use std::time::Duration;

use ctdozlite_native_video_codec::{VideoDecoder, VideoEncoder};
use ctdozlite_native_video_ingress::decode_queue::DecodeQueue;
use ctdozlite_native_video_ingress::ingress::VideoIngress;
use zalo_rust::media::{
    build_camera_ffmpeg_output_args, build_camera_ffmpeg_output_args_for_bitrate_fps,
    push_video_rtp_to_ingress, video_tx_interval_ms, OutboundVideoQueue,
    OUTBOUND_VIDEO_LIVE_EDGE_MAX, VIDEO_REMB_BITRATE_BPS, VIDEO_TX_INTERVAL_MS,
};

fn solid_rgb(width: usize, height: usize, color: [u8; 3]) -> Vec<u8> {
    color.repeat(width * height)
}

#[test]
fn ingress_recovers_immediately_when_idr_follows_sequence_gap() {
    let mut encoder = VideoEncoder::with_config(640, 480, 24.0, 800_000).unwrap();
    let idr_au = encoder
        .encode_rgb(&solid_rgb(640, 480, [30, 180, 220]), 640, 480, true)
        .unwrap();
    assert!(idr_au.len() > 200);

    let mut ingress = VideoIngress::new();
    let queue = DecodeQueue::default();

    assert!(!push_video_rtp_to_ingress(
        &mut ingress,
        &queue,
        10,
        90_000,
        true,
        &[0x00, 0x00, 0x00, 0x01, 0x41, 0x9A, 0x01],
    ));
    let _ = queue.pop(Duration::ZERO);

    let split = idr_au.len() / 2;
    let mut frag_start = vec![0x1C, 0x80];
    frag_start.extend_from_slice(&idr_au[..split]);
    let mut frag_end = vec![0x1C, 0x40];
    frag_end.extend_from_slice(&idr_au[split..]);

    assert!(push_video_rtp_to_ingress(
        &mut ingress,
        &queue,
        12,
        93_600,
        false,
        &frag_start,
    ));
    assert!(!push_video_rtp_to_ingress(
        &mut ingress,
        &queue,
        13,
        93_600,
        true,
        &frag_end,
    ));

    let (reset, maybe_au) = queue.pop(Duration::from_millis(10));
    assert!(reset);
    let recovered = maybe_au.expect("IDR following packet gap must still assemble");
    assert_eq!(recovered, idr_au);

    let mut decoder = VideoDecoder::new().unwrap();
    let frame = decoder.decode(&recovered).unwrap().expect("decoded recovery frame");
    assert_eq!((frame.width, frame.height), (640, 480));
}

#[test]
fn ingress_drops_mid_frame_fragment_after_gap_and_clears_synced() {
    let mut ingress = VideoIngress::new();
    let queue = DecodeQueue::default();
    queue.finish_frame();
    assert!(queue.synced.load(std::sync::atomic::Ordering::Acquire));

    assert!(!push_video_rtp_to_ingress(
        &mut ingress,
        &queue,
        20,
        180_000,
        true,
        &[0x00, 0x00, 0x00, 0x01, 0x41, 0x9A, 0x01],
    ));
    let _ = queue.pop(Duration::ZERO);

    assert!(push_video_rtp_to_ingress(
        &mut ingress,
        &queue,
        22,
        183_600,
        false,
        &[0x1C, 0x00, 0xDE, 0xAD, 0xBE, 0xEF],
    ));
    assert!(!queue.synced.load(std::sync::atomic::Ordering::Acquire));
    let (reset, maybe_au) = queue.pop(Duration::from_millis(10));
    assert!(reset);
    assert!(maybe_au.is_none());
}

#[test]
fn native_codec_roundtrips_640x480_bilinear_at_hd_bitrate() {
    let mut encoder = VideoEncoder::with_config(640, 480, 24.0, 800_000).unwrap();
    let mut rgb = solid_rgb(1280, 720, [20, 200, 60]);
    for y in 0..720 {
        for x in 0..320 {
            let i = (y * 1280 + x) * 3;
            rgb[i] = 220;
            rgb[i + 1] = 30;
            rgb[i + 2] = 30;
        }
    }
    let au = encoder.encode_rgb(&rgb, 1280, 720, true).unwrap();
    let mut decoder = VideoDecoder::new().unwrap();
    let frame = decoder.decode(&au).unwrap().expect("decoded 640x480 frame");
    assert_eq!((frame.width, frame.height), (640, 480));
    let green_center = &frame.rgba[(240 * 640 + 480) * 4..][..4];
    assert!(
        green_center[1] > 165 && green_center[0] < 65 && green_center[3] == 255,
        "{green_center:?}"
    );
    let red_left = &frame.rgba[(240 * 640 + 80) * 4..][..4];
    assert!(
        red_left[0] > 175 && red_left[1] < 70,
        "{red_left:?}"
    );
}

#[test]
fn video_tx_and_remb_constants_target_hd_call_quality() {
    let tx_interval_ms = std::hint::black_box(VIDEO_TX_INTERVAL_MS);
    let remb_bps = std::hint::black_box(VIDEO_REMB_BITRATE_BPS);
    assert!(tx_interval_ms <= 45);
    assert!(remb_bps >= 2_500_000);
}

#[test]
fn outbound_video_queue_preserves_fifo_p_frames_without_skipping() {
    let mut queue = OutboundVideoQueue::new(16);
    let idr = vec![0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x01];
    let p1 = vec![0x00, 0x00, 0x00, 0x01, 0x41, 0x9A, 0x01];
    let p2 = vec![0x00, 0x00, 0x00, 0x01, 0x41, 0x9A, 0x02];
    let p3 = vec![0x00, 0x00, 0x00, 0x01, 0x41, 0x9A, 0x03];

    queue.push(idr.clone());
    queue.push(p1.clone());
    queue.push(p2.clone());
    queue.push(p3.clone());
    assert_eq!(queue.len(), 4);
    assert!(!queue.is_empty());

    assert_eq!(queue.pop_next(), Some(idr));
    assert_eq!(queue.pop_next(), Some(p1));
    assert_eq!(queue.pop_next(), Some(p2));
    assert_eq!(queue.pop_next(), Some(p3));
    assert_eq!(queue.pop_next(), None);
    assert!(queue.is_empty());
}

#[test]
fn outbound_video_queue_fast_forwards_only_to_newer_idr() {
    let mut queue = OutboundVideoQueue::new(16);
    let idr1 = vec![0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x11];
    let p1 = vec![0x00, 0x00, 0x00, 0x01, 0x41, 0x9A, 0x21];
    let p2 = vec![0x00, 0x00, 0x00, 0x01, 0x41, 0x9A, 0x22];
    let idr2 = vec![0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x33];
    let p3 = vec![0x00, 0x00, 0x00, 0x01, 0x41, 0x9A, 0x44];

    queue.push(idr1);
    queue.push(p1);
    queue.push(p2);
    queue.push(idr2.clone());
    queue.push(p3.clone());

    assert_eq!(queue.pop_next(), Some(idr2));
    assert_eq!(queue.pop_next(), Some(p3));
    assert_eq!(queue.pop_next(), None);
}

#[test]
fn outbound_video_queue_drops_stale_backlog_without_idr_and_waits_for_next_idr() {
    let idr = vec![0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x01];
    let mut queue = OutboundVideoQueue::new(32);
    queue.push(idr.clone());
    assert_eq!(queue.pop_next(), Some(idr));

    let backlog = OUTBOUND_VIDEO_LIVE_EDGE_MAX + 2;
    for i in 0..backlog {
        queue.push(vec![0x00, 0x00, 0x00, 0x01, 0x41, 0x9A, i as u8]);
    }
    assert_eq!(queue.len(), backlog);
    assert_eq!(
        queue.pop_next(),
        None,
        "a stale P-only backlog must be dropped, not sent late"
    );
    assert!(queue.awaiting_idr());
    assert_eq!(queue.dropped_stale(), backlog as u64);
    assert!(queue.take_keyframe_request());
    assert!(!queue.take_keyframe_request());

    queue.push(vec![0x00, 0x00, 0x00, 0x01, 0x41, 0x9A, 0xEE]);
    assert_eq!(queue.len(), 0, "deltas are discarded while awaiting IDR");
    assert_eq!(queue.dropped_stale(), backlog as u64 + 1);
    assert_eq!(queue.pop_next(), None);

    let fresh_idr = vec![0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x77];
    queue.push(fresh_idr.clone());
    assert!(!queue.awaiting_idr());
    assert_eq!(queue.pop_next(), Some(fresh_idr));
}

#[test]
fn outbound_video_queue_sends_head_idr_from_overdeep_backlog_then_drops_stale_deltas() {
    let idr = vec![0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x21];
    let mut queue = OutboundVideoQueue::new(32);
    queue.push(idr.clone());
    for i in 0..OUTBOUND_VIDEO_LIVE_EDGE_MAX + 1 {
        queue.push(vec![0x00, 0x00, 0x00, 0x01, 0x41, 0x9A, 0x30 + i as u8]);
    }
    assert_eq!(
        queue.pop_next(),
        Some(idr),
        "a head IDR is decodable and current even in an over-deep queue"
    );
    assert_eq!(
        queue.pop_next(),
        None,
        "remaining stale deltas are dropped once the live edge is exceeded"
    );
    assert!(queue.awaiting_idr());
}

#[test]
fn video_tx_interval_ms_paces_both_ladder_modes_at_capture_rate() {
    assert_eq!(video_tx_interval_ms(false, 24), VIDEO_TX_INTERVAL_MS);
    assert_eq!(video_tx_interval_ms(false, 12), VIDEO_TX_INTERVAL_MS);
    assert_eq!(video_tx_interval_ms(true, 24), VIDEO_TX_INTERVAL_MS);
    assert_eq!(video_tx_interval_ms(true, 18), 55);
    assert_eq!(video_tx_interval_ms(true, 12), 83);
    assert_eq!(video_tx_interval_ms(true, 30), VIDEO_TX_INTERVAL_MS);
}

#[test]
fn camera_ffmpeg_args_follow_ladder_fps_and_keep_one_second_gop() {
    let base: Vec<String> = build_camera_ffmpeg_output_args()
        .iter()
        .map(|s| s.to_string())
        .collect();
    assert_eq!(
        build_camera_ffmpeg_output_args_for_bitrate_fps(750_000, 24),
        base,
        "the base bitrate/fps combination keeps the exact default args"
    );

    let low = build_camera_ffmpeg_output_args_for_bitrate_fps(300_000, 12);
    assert!(
        low.iter().any(|a| a.starts_with("fps=12,")),
        "fps filter must follow the ladder rate: {low:?}"
    );
    assert!(
        low.iter().any(|a| a.contains("keyint=12:min-keyint=6:")),
        "GOP must stay about one second at 12 fps: {low:?}"
    );
    assert!(
        low.windows(2).any(|w| w[0] == "-b:v" && w[1] == "300k"),
        "bitrate scaling must be preserved: {low:?}"
    );
}

#[test]
fn camera_ffmpeg_output_args_enable_low_latency_flush_and_quality_preset() {
    let args = build_camera_ffmpeg_output_args();
    let has_pair = |flag: &str, val: &str| args.windows(2).any(|w| w[0] == flag && w[1] == val);
    assert!(has_pair("-flush_packets", "1"));
    assert!(has_pair("-preset", "veryfast"));
    assert!(has_pair("-tune", "zerolatency"));
    assert!(has_pair("-bufsize", "380k"));
    assert!(args.iter().any(|arg| arg.contains("keyint=24")));
    assert!(!args.contains(&"ultrafast"));
    assert!(!args.contains(&"1600k"));
}

#[test]
fn call_trace_respects_dev_mode_gate() {
    zalo_rust::logger::init(false);
    if std::env::var_os("ZALO_CALL_TRACE").is_none() {
        assert!(!zalo_rust::call::call_trace_enabled());
    }
    zalo_rust::logger::init(true);
    assert!(zalo_rust::call::call_trace_enabled());
    zalo_rust::logger::init(false);
}
