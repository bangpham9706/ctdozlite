use std::time::{Duration, Instant};

use opus::{Application, Channels, Decoder, Encoder};
use zalo_rust::media::{
    decode_audio_frame, AudioJitterBuffer, AudioJitterConfig, AudioJitterPush, AudioPlayoutAction,
    BoundedAudioBuffer, AUDIO_JB_MAX_PACKETS, AUDIO_JB_MAX_TARGET_MS, AUDIO_JB_MIN_TARGET_MS,
    PLAYBACK_MAX_SAMPLES, PLAYBACK_TARGET_SAMPLES,
};

fn play(action: AudioPlayoutAction) -> (u64, Vec<u8>) {
    match action {
        AudioPlayoutAction::Play { seq, payload } => (seq, payload),
        AudioPlayoutAction::Conceal { seq, .. } => panic!("expected play, got conceal {seq}"),
    }
}

fn conceal(action: AudioPlayoutAction) -> (u64, u32) {
    match action {
        AudioPlayoutAction::Conceal { seq, frame_ms } => (seq, frame_ms),
        AudioPlayoutAction::Play { seq, .. } => panic!("expected conceal, got play {seq}"),
    }
}

fn sine_frame(freq: f32, phase0: usize) -> Vec<f32> {
    (0..320)
        .map(|i| 0.30 * (std::f32::consts::TAU * freq * (phase0 + i) as f32 / 16000.0).sin())
        .collect()
}

fn encode_packet(enc: &mut Encoder, frame: &[f32]) -> Vec<u8> {
    let mut buf = vec![0u8; 4000];
    let n = enc.encode_float(frame, &mut buf).unwrap();
    buf.truncate(n);
    buf
}

fn rms(frame: &[f32]) -> f32 {
    (frame.iter().map(|v| v * v).sum::<f32>() / frame.len().max(1) as f32).sqrt()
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
        jb.push(102, 1920, vec![3], now),
        AudioJitterPush::Inserted { .. }
    ));
    assert!(matches!(
        jb.push(101, 960, vec![2], now),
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
        (101, 20)
    );
    jb.push(102, 1920, vec![3], due + Duration::from_millis(30));
    assert_eq!(
        play(jb.poll(due + Duration::from_millis(60)).unwrap()),
        (102, vec![3])
    );
}

#[test]
fn jitter_buffer_concealment_does_not_consume_next_packet() {
    let now = Instant::now();
    let mut jb = AudioJitterBuffer::new(AudioJitterConfig::default());
    jb.push(100, 0, vec![1], now);
    jb.push(102, 1920, vec![3], now);
    let due = now + Duration::from_millis(60);
    assert_eq!(play(jb.poll(due).unwrap()), (100, vec![1]));
    assert_eq!(
        conceal(jb.poll(due + Duration::from_millis(20)).unwrap()),
        (101, 20)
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
        jb.push(s, (s as u32 - 1000) * 960, vec![s as u8], now);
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
    jb.push(100, 960, vec![1], now);
    let due = now + Duration::from_millis(60);
    assert_eq!(play(jb.poll(due).unwrap()), (100, vec![1]));
    assert_eq!(jb.push(99, 0, vec![0], due), AudioJitterPush::TooLate);
    assert_eq!(jb.push(100, 960, vec![1], due), AudioJitterPush::Duplicate);
    let stats = jb.stats();
    assert!(stats.late >= 1);
    assert!(stats.duplicates >= 1);
}

#[test]
fn jitter_buffer_handles_seq_and_rtp_ts_wrap() {
    let now = Instant::now();
    let mut jb = AudioJitterBuffer::new(AudioJitterConfig::default());
    jb.push(65534, u32::MAX - 960, vec![0], now);
    jb.push(65535, u32::MAX, vec![1], now);
    jb.push(0, 0, vec![2], now);
    jb.push(1, 960, vec![3], now);
    let mut plays = Vec::new();
    for ms in 0..200u64 {
        if let Some(AudioPlayoutAction::Play { seq, .. }) = jb.poll(now + Duration::from_millis(ms)) {
            plays.push(seq);
        }
    }
    assert_eq!(plays, vec![65534, 65535, 65536, 65537]);
}

#[test]
fn jitter_buffer_paces_960_ticks_as_20ms_at_48k_clock() {
    let now = Instant::now();
    let mut jb = AudioJitterBuffer::new(AudioJitterConfig::default());
    assert_eq!(jb.rtp_clock_rate(), 48000);
    jb.push(100, 0, vec![0], now);
    jb.push(101, 960, vec![1], now);
    let due = now + Duration::from_millis(60);
    assert_eq!(play(jb.poll(due).unwrap()), (100, vec![0]));
    assert!(jb.poll(due + Duration::from_millis(19)).is_none());
    assert_eq!(
        play(jb.poll(due + Duration::from_millis(20)).unwrap()),
        (101, vec![1])
    );
}

#[test]
fn jitter_buffer_paces_320_ticks_as_20ms_at_16k_clock() {
    let now = Instant::now();
    let config = AudioJitterConfig {
        rtp_clock_rate: 16000,
        ..AudioJitterConfig::default()
    };
    let mut jb = AudioJitterBuffer::new(config);
    assert_eq!(jb.rtp_clock_rate(), 16000);
    jb.push(100, 0, vec![0], now);
    jb.push(101, 320, vec![1], now);
    let due = now + Duration::from_millis(60);
    assert_eq!(play(jb.poll(due).unwrap()), (100, vec![0]));
    assert!(jb.poll(due + Duration::from_millis(19)).is_none());
    assert_eq!(
        play(jb.poll(due + Duration::from_millis(20)).unwrap()),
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
        ts = ts.wrapping_add(960);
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
        ts = ts.wrapping_add(960);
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
        jb.push(i, i as u32 * 960, vec![0], now);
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
    assert_eq!(jb.push(101, 960, vec![2], gap), AudioJitterPush::Flushed);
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
        jb.push(201, 6 * 48000, vec![2], jump),
        AudioJitterPush::Flushed
    );
    assert_eq!(
        play(jb.poll(jump + Duration::from_millis(60)).unwrap()),
        (201, vec![2])
    );
}

#[test]
fn opus_plc_concealment_emits_exactly_one_frame() {
    let mut enc = Encoder::new(16000, Channels::Mono, Application::Voip).unwrap();
    let frame = vec![0.2f32; 320];
    let packet = encode_packet(&mut enc, &frame);
    let mut dec = Decoder::new(16000, Channels::Mono).unwrap();
    let decoded = decode_audio_frame(&mut dec, &packet, 320).unwrap();
    assert_eq!(decoded.len(), 320);
    let plc = decode_audio_frame(&mut dec, &[], 320).unwrap();
    assert_eq!(plc.len(), 320);
}

#[test]
fn concealment_then_next_packet_keeps_signal_for_both_encoder_fec_modes() {
    for enc_fec in [false, true] {
        let mut enc = Encoder::new(16000, Channels::Mono, Application::Voip).unwrap();
        enc.set_inband_fec(enc_fec).unwrap();
        enc.set_packet_loss_perc(20).unwrap();
        let frames: Vec<Vec<u8>> = (0..12usize)
            .map(|k| encode_packet(&mut enc, &sine_frame(440.0, 320 * k)))
            .collect();

        let mut dec_ref = Decoder::new(16000, Channels::Mono).unwrap();
        let mut ref_b = Vec::new();
        for frame in &frames {
            ref_b = decode_audio_frame(&mut dec_ref, frame, 320).unwrap();
        }
        assert_eq!(ref_b.len(), 320);

        let mut dec = Decoder::new(16000, Channels::Mono).unwrap();
        for frame in &frames[..10] {
            decode_audio_frame(&mut dec, frame, 320).unwrap();
        }
        let plc = decode_audio_frame(&mut dec, &[], 320).unwrap();
        assert_eq!(plc.len(), 320, "enc_fec={enc_fec} concealment length");
        let got_b = decode_audio_frame(&mut dec, &frames[11], 320).unwrap();
        assert_eq!(got_b.len(), 320, "enc_fec={enc_fec} next packet length");
        let ratio = rms(&got_b) / rms(&ref_b).max(f32::EPSILON);
        assert!(
            (0.5..=1.3).contains(&ratio),
            "enc_fec={enc_fec} next-frame rms ratio {ratio} vs no-loss reference"
        );
    }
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

#[test]
fn jitter_buffer_stops_concealing_at_cap_and_reanchors_on_next_packet() {
    let now = Instant::now();
    let config = AudioJitterConfig {
        max_consecutive_conceal_frames: 3,
        ..AudioJitterConfig::default()
    };
    let mut jb = AudioJitterBuffer::new(config);
    jb.push(100, 0, vec![1], now);
    let due = now + Duration::from_millis(60);
    assert_eq!(play(jb.poll(due).unwrap()), (100, vec![1]));
    for i in 0..3u64 {
        assert_eq!(
            conceal(jb.poll(due + Duration::from_millis(20 * (i + 1))).unwrap()),
            (101 + i, 20)
        );
    }
    assert!(jb.poll(due + Duration::from_millis(80)).is_none());
    assert!(jb.poll(due + Duration::from_millis(5000)).is_none());
    assert_eq!(jb.stats().plc_frames, 3);
    let later = due + Duration::from_millis(1000);
    jb.push(200, 100 * 960, vec![9], later);
    let target = jb.stats().target_ms as u64;
    assert!(jb.poll(later + Duration::from_millis(target - 1)).is_none());
    assert_eq!(
        play(jb.poll(later + Duration::from_millis(target)).unwrap()),
        (200, vec![9])
    );
}

#[test]
fn played_packet_resets_consecutive_concealment() {
    let now = Instant::now();
    let config = AudioJitterConfig {
        max_consecutive_conceal_frames: 2,
        ..AudioJitterConfig::default()
    };
    let mut jb = AudioJitterBuffer::new(config);
    jb.push(100, 0, vec![1], now);
    let due = now + Duration::from_millis(60);
    assert_eq!(play(jb.poll(due).unwrap()), (100, vec![1]));
    assert_eq!(
        conceal(jb.poll(due + Duration::from_millis(20)).unwrap()),
        (101, 20)
    );
    jb.push(102, 1920, vec![3], due + Duration::from_millis(25));
    assert_eq!(
        play(jb.poll(due + Duration::from_millis(80)).unwrap()),
        (102, vec![3])
    );
    assert_eq!(
        conceal(jb.poll(due + Duration::from_millis(100)).unwrap()),
        (103, 20)
    );
    assert_eq!(
        conceal(jb.poll(due + Duration::from_millis(120)).unwrap()),
        (104, 20)
    );
    assert!(jb.poll(due + Duration::from_millis(140)).is_none());
}

#[test]
fn duplicate_packets_do_not_extend_stream_life() {
    let now = Instant::now();
    let mut jb = AudioJitterBuffer::new(AudioJitterConfig::default());
    jb.push(100, 0, vec![1], now);
    let dup_at = now + Duration::from_millis(1500);
    assert_eq!(jb.push(100, 0, vec![1], dup_at), AudioJitterPush::Duplicate);
    let later = now + Duration::from_millis(2600);
    assert_eq!(jb.push(101, 960, vec![2], later), AudioJitterPush::Flushed);
}

#[test]
fn jitter_buffer_bounds_buffered_payload_bytes() {
    let now = Instant::now();
    let config = AudioJitterConfig {
        max_buffered_bytes: 4000,
        ..AudioJitterConfig::default()
    };
    let mut jb = AudioJitterBuffer::new(config);
    for i in 0..10u16 {
        jb.push(i, i as u32 * 960, vec![0u8; 1000], now);
    }
    let stats = jb.stats();
    assert!(
        stats.buffered_bytes <= 4000,
        "buffered {}",
        stats.buffered_bytes
    );
    assert!(stats.flushed > 0);
}
