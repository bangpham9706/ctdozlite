use zalo_rust::media::{
    is_stale_media_datagram, BoundedAudioBuffer, CallApm, CaptureResampler, PlaybackResampler,
    CAPTURE_MAX_SAMPLES, CAPTURE_TARGET_SAMPLES, FRAME_SAMPLES, PLAYBACK_MAX_SAMPLES,
    PLAYBACK_TARGET_SAMPLES, SAMPLE_RATE,
};

#[test]
fn apm_does_not_buffer_frames() {
    let mut apm = CallApm::new();
    let total_frames = 50usize;
    let mut outputs: Vec<f32> = Vec::new();
    for i in 0..total_frames {
        apm.push_render(&[0.0; FRAME_SAMPLES]);
        let mut frame: Vec<f32> = (0..FRAME_SAMPLES)
            .map(|n| {
                let t = (i * FRAME_SAMPLES + n) as f32 / SAMPLE_RATE as f32;
                0.2 * (std::f32::consts::TAU * 440.0 * t).sin()
            })
            .collect();
        apm.process_frame(&mut frame);
        assert_eq!(frame.len(), FRAME_SAMPLES);
        assert!(frame.iter().all(|s| s.is_finite()));
        outputs.extend_from_slice(&frame);
    }
    assert_eq!(outputs.len(), total_frames * FRAME_SAMPLES);
    let tail = &outputs[(total_frames - 1) * FRAME_SAMPLES..];
    let tail_rms =
        (tail.iter().map(|s| s * s).sum::<f32>() / tail.len() as f32).sqrt();
    assert!(
        tail_rms > 0.01,
        "the last frame must not be stuck in an internal queue (rms={tail_rms})"
    );
}

#[test]
fn playback_buffer_caps_massive_startup_burst_to_target_window() {
    let mut buf = BoundedAudioBuffer::new(PLAYBACK_MAX_SAMPLES, PLAYBACK_TARGET_SAMPLES);
    for pkt_idx in 0..314u32 {
        let val = (pkt_idx as f32) / 1000.0;
        let frame = vec![val; FRAME_SAMPLES];
        buf.push_samples(&frame);
        assert!(
            buf.len() <= PLAYBACK_MAX_SAMPLES,
            "playback buffer exceeded max at pkt {pkt_idx}: {}",
            buf.len()
        );
    }

    assert!(buf.buffered_ms() <= 160);
    assert!(
        buf.dropped_samples() > 95_000,
        "expected >95_000 dropped samples, got {}",
        buf.dropped_samples()
    );

    let mut last_samples = Vec::new();
    while let Some(s) = buf.pop_front() {
        last_samples.push(s);
    }
    let newest_expected = 313.0_f32 / 1000.0;
    let tail = last_samples.last().copied().unwrap_or(0.0);
    assert!(
        (tail - newest_expected).abs() < 1e-4,
        "expected newest tail sample {newest_expected}, got {tail}"
    );
}

#[test]
fn playback_buffer_crossfades_overflow_splice_without_hard_step() {
    let mut buf = BoundedAudioBuffer::new(FRAME_SAMPLES * 2, FRAME_SAMPLES);
    let first = vec![0.8_f32; FRAME_SAMPLES * 2];
    buf.push_samples(&first);
    let second = vec![-0.8_f32; FRAME_SAMPLES];
    let dropped = buf.push_samples(&second);
    assert_eq!(dropped, FRAME_SAMPLES * 2);

    let first_kept = buf.pop_front().unwrap_or(0.0);
    assert!(
        first_kept > -0.75 && first_kept < 0.8,
        "expected crossfaded splice sample between -0.8 and 0.8, got {first_kept}"
    );
}

#[test]
fn capture_buffer_bounds_tx_backlog_below_120ms() {
    let mut buf = BoundedAudioBuffer::new(CAPTURE_MAX_SAMPLES, CAPTURE_TARGET_SAMPLES);
    for chunk_idx in 0..50u32 {
        let marker = (chunk_idx as f32) * 0.01;
        let frame = vec![marker; FRAME_SAMPLES];
        buf.push_samples(&frame);
        assert!(buf.len() <= CAPTURE_MAX_SAMPLES);
        assert!(buf.buffered_ms() <= 120);
    }

    assert!(buf.dropped_samples() > 0);
    let mut tail = 0.0_f32;
    while let Some(s) = buf.pop_front() {
        tail = s;
    }
    assert!(
        (tail - 0.49).abs() < 1e-4,
        "expected latest sample ~0.49, got {tail}"
    );
}

#[test]
fn capture_resampler_preserves_exact_duration_across_rates() {
    for &(in_rate, in_channels, chunk_frames) in &[
        (8000u32, 1usize, 160usize),
        (16000, 1, 320),
        (44100, 2, 441),
        (44100, 2, 512),
        (48000, 2, 480),
        (96000, 2, 960),
    ] {
        let mut resampler = CaptureResampler::new(in_rate, SAMPLE_RATE, in_channels);
        let mut out = Vec::new();
        let total_in_frames = in_rate as usize;
        let mut processed = 0usize;
        while processed < total_in_frames {
            let n = chunk_frames.min(total_in_frames - processed);
            let mut interleaved = Vec::with_capacity(n * in_channels);
            for f in 0..n {
                let sample = (((processed + f) as f32) * 0.01).sin() * 0.5;
                for _ in 0..in_channels {
                    interleaved.push(sample);
                }
            }
            resampler.process(&interleaved, &mut out);
            processed += n;
        }
        let diff = (out.len() as isize - SAMPLE_RATE as isize).abs();
        assert!(
            diff <= 2,
            "rate={in_rate} ch={in_channels} chunk={chunk_frames}: emitted {} (expected ~16000)",
            out.len()
        );
    }
}

#[test]
fn playback_resampler_drains_at_exact_realtime_rate_across_output_rates() {
    for &(out_rate, out_channels, chunk_frames) in &[
        (8000u32, 1usize, 160usize),
        (16000, 1, 320),
        (44100, 2, 441),
        (44100, 2, 512),
        (48000, 2, 480),
        (96000, 2, 960),
    ] {
        let mut queue = BoundedAudioBuffer::new(SAMPLE_RATE as usize * 2, SAMPLE_RATE as usize);
        let input: Vec<f32> = (0..SAMPLE_RATE as usize)
            .map(|i| ((i as f32) * 0.02).sin() * 0.4)
            .collect();
        queue.push_samples(&input);

        let mut resampler = PlaybackResampler::new(SAMPLE_RATE, out_rate, out_channels);
        let mut total_out_frames = 0usize;
        let target_out_frames = out_rate as usize;
        let mut out_buf = vec![0.0_f32; chunk_frames * out_channels];
        while total_out_frames < target_out_frames {
            let frames = chunk_frames.min(target_out_frames - total_out_frames);
            let slice_len = frames * out_channels;
            resampler.fill_output(&mut queue, &mut out_buf[..slice_len]);
            for f in 0..frames {
                let c0 = out_buf[f * out_channels];
                for ch in 1..out_channels {
                    assert!(
                        (out_buf[f * out_channels + ch] - c0).abs() < 1e-6,
                        "channel mismatch at rate={out_rate}"
                    );
                }
            }
            total_out_frames += frames;
        }
        assert!(
            queue.len() <= 2,
            "rate={out_rate} ch={out_channels} chunk={chunk_frames}: remaining {} samples",
            queue.len()
        );

        let mut underrun_buf = vec![9.0_f32; 64 * out_channels];
        resampler.fill_output(&mut queue, &mut underrun_buf);
        resampler.fill_output(&mut queue, &mut underrun_buf);
        assert!(underrun_buf.iter().all(|&s| s == 0.0));
    }
}

#[test]
fn stale_media_datagram_classifier_drops_rtp_and_preserves_control_and_rtcp() {
    let mut rtp_audio = vec![0x04u8];
    rtp_audio.extend_from_slice(&[0x80, 112, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1, 0xAB]);
    assert!(is_stale_media_datagram(&rtp_audio));

    let mut rtp_video_97 = vec![0x0Eu8];
    rtp_video_97.extend_from_slice(&[0x80, 97, 0, 2, 0, 0, 0, 2, 0, 0, 0, 1, 0xCD]);
    assert!(is_stale_media_datagram(&rtp_video_97));

    let mut rtp_video_98 = vec![0x0Eu8];
    rtp_video_98.extend_from_slice(&[0x80, 98, 0, 3, 0, 0, 0, 3, 0, 0, 0, 1, 0xEF]);
    assert!(is_stale_media_datagram(&rtp_video_98));

    let raw_rtp = vec![0x80u8, 112, 0, 4, 0, 0, 0, 4, 0, 0, 0, 1, 0x11];
    assert!(is_stale_media_datagram(&raw_rtp));

    let mut rtcp_sr = vec![0x05u8, 1, 2, 3, 4];
    rtcp_sr.extend_from_slice(&[0x80, 200, 0, 6, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0]);
    assert!(!is_stale_media_datagram(&rtcp_sr));

    let mut rtcp_rr = vec![0x0Fu8, 1, 2, 3, 4];
    rtcp_rr.extend_from_slice(&[0x80, 201, 0, 1, 0, 0, 0, 1, 0, 0, 0, 0]);
    assert!(!is_stale_media_datagram(&rtcp_rr));

    let zrtp_02_7e = vec![0x02u8, 0x7E, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    assert!(!is_stale_media_datagram(&zrtp_02_7e));

    let zrtp_01_01 = vec![0x01u8, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    assert!(!is_stale_media_datagram(&zrtp_01_01));
}
