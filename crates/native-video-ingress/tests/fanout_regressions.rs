//! Bounded call-video fanout: delivery, backpressure and keyframe resume.

use ctdozlite_native_video_ingress::fanout::{VideoAu, VideoFanout, MAX_AU_BYTES};
use std::sync::Arc;
use std::time::Duration;

fn au(keyframe: bool, seq: u32) -> VideoAu {
    au_for("call_remote_video", keyframe, seq)
}

fn au_for(stream_key: &str, keyframe: bool, seq: u32) -> VideoAu {
    VideoAu {
        stream_key: stream_key.to_string(),
        data: Arc::new(vec![seq as u8; 4]),
        keyframe,
        seq,
        ts: seq,
    }
}

#[test]
fn delivers_every_unit_to_each_consumer() {
    let fanout = VideoFanout::new(8);
    let a = fanout.subscribe();
    let b = fanout.subscribe();
    fanout.publish(au(true, 0));
    fanout.publish(au(false, 1));
    assert_eq!(a.try_recv().map(|au| au.seq), Some(0));
    assert_eq!(a.try_recv().map(|au| au.seq), Some(1));
    assert_eq!(b.try_recv().map(|au| au.seq), Some(0));
    assert_eq!(b.try_recv().map(|au| au.seq), Some(1));
    assert!(a.try_recv().is_none());
}

#[test]
fn late_subscriber_waits_for_a_keyframe() {
    let fanout = VideoFanout::new(8);
    let late = fanout.subscribe();
    fanout.publish(au(false, 0));
    fanout.publish(au(false, 1));
    assert!(late.try_recv().is_none(), "no IDR yet: nothing to decode");
    fanout.publish(au(true, 2));
    fanout.publish(au(false, 3));
    assert_eq!(late.try_recv().map(|au| au.seq), Some(2));
    assert_eq!(late.try_recv().map(|au| au.seq), Some(3));
}

#[test]
fn slow_consumer_loses_backlog_and_resumes_on_keyframe() {
    let fanout = VideoFanout::new(2);
    let slow = fanout.subscribe();
    let fast = fanout.subscribe();
    fanout.publish(au(true, 0));
    assert_eq!(slow.try_recv().map(|au| au.seq), Some(0));
    fanout.publish(au(false, 1));
    fanout.publish(au(false, 2));
    fanout.publish(au(false, 3));
    assert!(
        slow.try_recv().is_none(),
        "overflowed consumer waits for an IDR"
    );
    fanout.publish(au(true, 4));
    assert_eq!(slow.try_recv().map(|au| au.seq), Some(4));
    assert_eq!(
        fast.try_recv().map(|au| au.seq),
        Some(4),
        "keyframe resumes every consumer"
    );
    assert!(fanout.dropped() > 0);
}

#[test]
fn bounded_queue_drops_backlog_instead_of_growing() {
    let fanout = VideoFanout::new(3);
    let rx = fanout.subscribe();
    fanout.publish(au(true, 0));
    assert_eq!(rx.try_recv().map(|au| au.seq), Some(0));
    for seq in 1..=3 {
        fanout.publish(au(false, seq));
    }
    fanout.publish(au(false, 4));
    assert!(
        rx.try_recv().is_none(),
        "a full queue is cleared, never extended, and waits for an IDR"
    );
    fanout.publish(au(true, 5));
    assert_eq!(rx.try_recv().map(|au| au.seq), Some(5));
}

#[test]
fn oversize_and_empty_units_are_rejected() {
    let fanout = VideoFanout::new(2);
    let rx = fanout.subscribe();
    fanout.publish(au(true, 0));
    assert!(rx.try_recv().is_some());
    fanout.publish(VideoAu {
        stream_key: "k".to_string(),
        data: Arc::new(vec![0u8; MAX_AU_BYTES + 1]),
        keyframe: true,
        seq: 1,
        ts: 1,
    });
    fanout.publish(VideoAu {
        stream_key: "k".to_string(),
        data: Arc::new(Vec::new()),
        keyframe: true,
        seq: 2,
        ts: 2,
    });
    assert!(rx.try_recv().is_none());
    assert_eq!(fanout.dropped(), 2);
}

#[test]
fn recv_timeout_returns_none_without_traffic() {
    let fanout = VideoFanout::new(2);
    let rx = fanout.subscribe();
    assert!(rx.recv_timeout(Duration::from_millis(20)).is_none());
}

#[test]
fn keyframe_arms_only_its_own_stream() {
    let fanout = VideoFanout::new(8);
    let rx = fanout.subscribe();
    fanout.publish(au_for("call_local_video", true, 0));
    fanout.publish(au_for("call_remote_video", false, 1));
    fanout.publish(au_for("call_remote_video", true, 2));
    fanout.publish(au_for("call_remote_video", false, 3));
    fanout.publish(au_for("call_local_video", false, 4));
    let received: Vec<(String, u32)> = (0..4)
        .filter_map(|_| rx.try_recv())
        .map(|au| (au.stream_key, au.seq))
        .collect();
    assert_eq!(
        received,
        vec![
            ("call_local_video".to_string(), 0),
            ("call_remote_video".to_string(), 2),
            ("call_remote_video".to_string(), 3),
            ("call_local_video".to_string(), 4),
        ],
        "a local IDR must not arm the remote stream, and vice versa"
    );
    assert!(rx.try_recv().is_none());
    assert_eq!(fanout.dropped(), 1, "only the unarmed remote delta is dropped");
}

#[test]
fn overflow_disarms_only_the_overflowing_stream() {
    let fanout = VideoFanout::new(3);
    let rx = fanout.subscribe();
    fanout.publish(au_for("call_local_video", true, 0));
    fanout.publish(au_for("call_remote_video", true, 1));
    fanout.publish(au_for("call_remote_video", false, 2));
    fanout.publish(au_for("call_remote_video", false, 3));
    fanout.publish(au_for("call_local_video", false, 4));
    fanout.publish(au_for("call_remote_video", false, 5));
    fanout.publish(au_for("call_remote_video", true, 6));
    let received: Vec<u32> = (0..3).filter_map(|_| rx.try_recv()).map(|au| au.seq).collect();
    assert_eq!(
        received,
        vec![0, 4, 6],
        "remote overflow drops only queued remote units; the local unit stays deliverable"
    );
    assert!(rx.try_recv().is_none());
}

#[test]
fn dropped_consumer_does_not_stall_the_producer() {
    let fanout = VideoFanout::new(2);
    drop(fanout.subscribe());
    let survivor = fanout.subscribe();
    fanout.publish(au(true, 7));
    assert_eq!(survivor.try_recv().map(|au| au.seq), Some(7));
}
