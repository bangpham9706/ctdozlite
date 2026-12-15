use std::time::{Duration, Instant};

use opus::{Application, Channels, Decoder, Encoder};
use zalo_rust::media::{
    AudioJitterBuffer, AudioJitterConfig, AudioJitterPush, AudioPlayoutAction, BoundedAudioBuffer,
    AUDIO_JB_MAX_PACKETS, AUDIO_JB_MAX_TARGET_MS, AUDIO_JB_MIN_TARGET_MS, MAX_DECODE_SAMPLES,
    PLAYBACK_MAX_SAMPLES, PLAYBACK_TARGET_SAMPLES,
};

fn play(action: AudioPlayoutAction) -> (u64, Vec<u8>) {
    match action {
        AudioPlayoutAction::Play { seq, payload } => (seq, payload),
        AudioPlayoutAction::Conceal { seq, .. } => panic!("expected play, got conceal {seq}"),
    }
}

fn conceal(action: AudioPlayoutAction) -> (u64, Option<Vec<u8>>) {
    match action {
        AudioPlayoutAction::Conceal { seq, fec_payload } => (seq, fec_payload),
        AudioPlayoutAction::Play { seq, .. } => panic!("expected conceal, got play {seq}"),
    }
}

#[test]
fn jitter_buffer_reorders_packets_and_plays_in_rtp_order() {
    let now = Instant::now();
    let mut jb = AudioJitterBuffer::new(AudioJitterConfig::default());
    assert_eq!(
        jb.push(100, 0, vec![1], now),
        AudioJitterPush::Inserted { seq_ext: 100 }
    );
    assert!(matches!(
        jb.push(102, 640, vec![3], now),
        AudioJitterPush::Inserted { .. }
    ));
    assert!(matches!(
        jb.push(101, 320, vec![2], now),
        AudioJitterPush::Reordered { .. }
    ));
    let due = now + Duration::from_millis(60);
    assert_eq!(play(jb.poll(due).unwrap()), (100, vec![1]));
    assert_eq!(
        play(jb.poll(due + Duration::from_millis(20)).unwrap()),
        (101, vec![2])
    );
    assert_eq!(
        play(jb.poll(due + Duration::from_millis(40)).unwrap()),
        (102, vec![3])
    );
}

#[test]
fn jitter_buffer_conceals_missing_packet_after_deadline() {
    let now = Instant::now();
    let mut jb = AudioJitterBuffer::new(AudioJitterConfig::default());
    jb.push(100, 0, vec![1], now);
    let due = now + Duration::from_millis(60);
    assert_eq!(play(jb.poll(due).unwrap()), (100, vec![1]));
    assert_eq!(
        conceal(jb.poll(due + Duration::from_millis(20)).unwrap()),
        (101, None)
    );
    jb.push(102, 640, vec![3], due + Duration::from_millis(30));
    assert_eq!(
        play(jb.poll(due + Duration::from_millis(60)).unwrap()),
        (102, vec![3])
    );
}

#[test]
fn jitter_buffer_offers_next_payload_as_fec() {
    let now = Instant::now();
    let mut jb = AudioJitterBuffer::new(AudioJitterConfig::default());
    jb.push(100, 0, vec![1], now);
    jb.push(102, 640, vec![3], now);
    let due = now + Duration::from_millis(60);
    assert_eq!(play(jb.poll(due).unwrap()), (100, vec![1]));
    assert_eq!(
        conceal(jb.poll(due + Duration::from_millis(20)).unwrap()),
        (101, Some(vec![3]))
    );
    assert_eq!(
        play(jb.poll(due + Duration::from_millis(60)).unwrap()),
        (102, vec![3])
    );
}

#[test]
fn jitter_buffer_never_plays_early_or_out_of_order() {
    let now = Instant::now();
    let mut jb = AudioJitterBuffer::new(AudioJitterConfig::default());
    let mut seqs: Vec<u16> = (1000..1040).collect();
    let mut state = 0x1234_5678u32;
    for i in (1..seqs.len()).rev() {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let j = (state as usize) % (i + 1);
        seqs.swap(i, j);
    }
    let first = seqs.iter().position(|&s| s == 1000).unwrap();
    seqs.swap(0, first);
    for &s in &seqs {
        jb.push(s, (s as u32 - 1000) * 320, vec![s as u8], now);
    }
    let target = jb.stats().target_ms;
    let mut plays: Vec<(u64, u64)> = Vec::new();
    for ms in 0..3000u64 {
        if let Some(AudioPlayoutAction::Play { seq, .. }) = jb.poll(now + Duration::from_millis(ms)) {
            plays.push((ms, seq));
        }
        if plays.len() == 40 {
            break;
        }
    }
    assert_eq!(plays.len(), 40, "every buffered packet must play");
    assert!(plays.windows(2).all(|w| w[0].1 < w[1].1));
    for (ms, seq) in plays {
        let offset = (seq - 1000) * 20;
        assert!(
            ms >= offset + target as u64,
            "seq {seq} played at {ms} ms before due {} ms",
            offset + target as u64
        );
    }
}

#[test]
fn jitter_buffer_drops_late_and_duplicate_packets() {
    let now = Instant::now();
    let mut jb = AudioJitterBuffer::new(AudioJitterConfig::default());
    jb.push(100, 320, vec![1], now);
    let due = now + Duration::from_millis(60);
    assert_eq!(play(jb.poll(due).unwrap()), (100, vec![1]));
    assert_eq!(jb.push(99, 0, vec![0], due), AudioJitterPush::TooLate);
    assert_eq!(jb.push(100, 320, vec![1], due), AudioJitterPush::Duplicate);
    let stats = jb.stats();
    assert!(stats.late >= 1);
    assert!(stats.duplicates >= 1);
}

#[test]
fn jitter_buffer_handles_seq_and_rtp_ts_wrap() {
    let now = Instant::now();
    let mut jb = AudioJitterBuffer::new(AudioJitterConfig::default());
    jb.push(65534, u32::MAX - 320, vec![0], now);
    jb.push(65535, u32::MAX, vec![1], now);
    jb.push(0, 0, vec![2], now);
    jb.push(1, 320, vec![3], now);
    let mut plays = Vec::new();
    for ms in 0..200u64 {
        if let Some(AudioPlayoutAction::Play { seq, .. }) = jb.poll(now + Duration::from_millis(ms)) {
            plays.push(seq);
        }
    }
    assert_eq!(plays, vec![65534, 65535, 65536, 65537]);
}

#[test]
fn jitter_buffer_paces_60ms_packets() {
    let now = Instant::now();
    let mut jb = AudioJitterBuffer::new(AudioJitterConfig::default());
    jb.push(100, 0, vec![0], now);
    jb.push(101, 960, vec![1], now);
    let due = now + Duration::from_millis(60);
    assert_eq!(play(jb.poll(due).unwrap()), (100, vec![0]));
    assert!(jb.poll(due + Duration::from_millis(20)).is_none());
    assert_eq!(
        play(jb.poll(due + Duration::from_millis(60)).unwrap()),
        (101, vec![1])
    );
}

#[test]
fn jitter_buffer_target_delay_adapts_within_bounds() {
    let now = Instant::now();
    let mut jb = AudioJitterBuffer::new(AudioJitterConfig::default());
    let mut ts = 0u32;
    let mut arrival = now;
    jb.push(0, ts, vec![0], arrival);
    for i in 1..40u16 {
        ts = ts.wrapping_add(320);
        arrival += if i % 2 == 1 {
            Duration::from_millis(320)
        } else {
            Duration::from_millis(20)
        };
        jb.push(i, ts, vec![i as u8], arrival);
    }
    let high = jb.stats().target_ms;
    assert!(
        high >= 150,
        "jitter spikes must raise the target, got {high}"
    );
    assert!(high <= AUDIO_JB_MAX_TARGET_MS);
    for i in 40..3640u16 {
        ts = ts.wrapping_add(320);
        arrival += Duration::from_millis(20);
        jb.push(i, ts, vec![0], arrival);
    }
    let low = jb.stats().target_ms;
    assert!(low < high, "steady arrivals must lower the target");
    assert!((AUDIO_JB_MIN_TARGET_MS..=AUDIO_JB_MAX_TARGET_MS).contains(&low));
}

#[test]
fn jitter_buffer_capacity_is_bounded() {
    let now = Instant::now();
    let mut jb = AudioJitterBuffer::new(AudioJitterConfig::default());
    for i in 0..250u16 {
        jb.push(i, i as u32 * 320, vec![0], now);
    }
    let stats = jb.stats();
    assert!(stats.max_depth <= AUDIO_JB_MAX_PACKETS);
    assert!(stats.flushed > 0);
}

#[test]
fn jitter_buffer_resets_on_long_gap_or_ts_jump() {
    let now = Instant::now();
    let mut jb = AudioJitterBuffer::new(AudioJitterConfig::default());
    jb.push(100, 0, vec![1], now);
    let gap = now + Duration::from_millis(3000);
    assert_eq!(jb.push(101, 320, vec![2], gap), AudioJitterPush::Flushed);
    assert_eq!(
        play(jb.poll(gap + Duration::from_millis(60)).unwrap()),
        (101, vec![2])
    );
    assert!(matches!(
        jb.poll(gap + Duration::from_millis(80)),
        Some(AudioPlayoutAction::Conceal { seq: 102, .. })
    ));

    let mut jb = AudioJitterBuffer::new(AudioJitterConfig::default());
    jb.push(200, 0, vec![1], now);
    let jump = now + Duration::from_millis(10);
    assert_eq!(
        jb.push(201, 6 * 16000, vec![2], jump),
        AudioJitterPush::Flushed
    );
    assert_eq!(
        play(jb.poll(jump + Duration::from_millis(60)).unwrap()),
        (201, vec![2])
    );
}

#[test]
fn opus_fec_decode_recovers_lost_frame_then_decodes_next() {
    let mut enc = Encoder::new(16000, Channels::Mono, Application::Voip).unwrap();
    enc.set_inband_fec(true).unwrap();
    enc.set_packet_loss_perc(20).unwrap();
    let frame_a = vec![0.1f32; 320];
    let frame_b = vec![-0.1f32; 320];
    let mut pa = vec![0u8; 4000];
    let mut pb = vec![0u8; 4000];
    let na = enc.encode_float(&frame_a, &mut pa).unwrap();
    let nb = enc.encode_float(&frame_b, &mut pb).unwrap();
    let mut dec = Decoder::new(16000, Channels::Mono).unwrap();
    let mut pcm = vec![0f32; MAX_DECODE_SAMPLES];
    assert!(dec.decode_float(&pa[..na], &mut pcm, false).is_ok());
    let recovered = dec.decode_float(&pb[..nb], &mut pcm, true).unwrap();
    assert!(recovered > 0);
    let normal = dec.decode_float(&pb[..nb], &mut pcm, false).unwrap();
    assert!(normal > 0);
}

#[test]
fn opus_plc_decode_with_empty_payload_produces_frame() {
    let mut enc = Encoder::new(16000, Channels::Mono, Application::Voip).unwrap();
    let frame = vec![0.2f32; 320];
    let mut packet = vec![0u8; 4000];
    let n = enc.encode_float(&frame, &mut packet).unwrap();
    let mut dec = Decoder::new(16000, Channels::Mono).unwrap();
    let mut pcm = vec![0f32; MAX_DECODE_SAMPLES];
    assert!(dec.decode_float(&packet[..n], &mut pcm, false).is_ok());
    let plc = dec.decode_float(&[], &mut pcm, false).unwrap();
    assert!(plc > 0);
}

#[test]
fn playback_buffer_absorbs_jitter_buffer_burst() {
    let mut buf = BoundedAudioBuffer::new(PLAYBACK_MAX_SAMPLES, PLAYBACK_TARGET_SAMPLES);
    for i in 0..20u32 {
        let frame = vec![(i as f32) / 100.0; 320];
        buf.push_samples(&frame);
        assert!(buf.len() <= PLAYBACK_MAX_SAMPLES);
    }
    assert!(buf.buffered_ms() <= 160);
}
