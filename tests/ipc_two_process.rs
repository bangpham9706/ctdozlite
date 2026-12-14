//! Two-process IPC integration tests (milestone 1, ADR 0005 frozen protocol):
//! length-prefix framing over a Unix socket pair and daemon probing.
//!
//! Public surface is the real transport (`feat/ipc-viewer`), adapted by
//! the integrator: `write_frame(&mut impl Write, payload: &[u8])`,
//! `read_frame(&mut impl Read) -> io::Result<Vec<u8>>` (clean EOF surfaces
//! as an `UnexpectedEof` error from `read_exact`, there is no `Option`),
//! `read_envelope::<ServerMsg>` for typed frames,
//! `probe_daemon(timeout: Duration, open_thread, want_show) -> ProbeResult`,
//! and `daemon_endpoint() -> PathBuf` naming `ctdozlite-ipc.sock`.
//!
//! No daemon is bound, no network is touched, and nothing here reads or
//! writes the real user data dir: `probe_daemon` only looks for
//! `ctdozlite-ipc.sock` relative to the test process cwd (the repo root
//! under `cargo test`); the probe test skips when that socket exists at
//! either check (before or after probing), so a daemon starting
//! mid-test cannot cause a spurious failure.
#![cfg(unix)]

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use zalo_rust::ipc::{
    daemon_endpoint, probe_daemon, read_envelope, read_frame, write_frame, ProbeResult,
    ServerMsg, MAX_FRAME_BYTES,
};

/// Generous read timeout so a broken reader fails the test instead of
/// hanging the suite; correct readers answer instantly.
const IO_TIMEOUT: Duration = Duration::from_secs(5);

fn pair() -> (UnixStream, UnixStream) {
    let (a, b) = UnixStream::pair().unwrap();
    a.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
    b.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
    a.set_write_timeout(Some(IO_TIMEOUT)).unwrap();
    b.set_write_timeout(Some(IO_TIMEOUT)).unwrap();
    (a, b)
}

/// Manual `u32` LE length-prefix framing, for tests that bypass
/// `write_frame` (split writes, crafted bad headers).
fn frame_bytes(payload: &[u8]) -> Vec<u8> {
    let mut out = (payload.len() as u32).to_le_bytes().to_vec();
    out.extend_from_slice(payload);
    out
}

#[test]
fn two_frames_roundtrip_in_order() {
    let (mut writer, mut reader) = pair();
    let first: &[u8] = br#"{"v":1,"seq":1,"body":{"t":"ping","nonce":42}}"#;
    let second: &[u8] = "second frame: xin chào IPC ✓".as_bytes();
    write_frame(&mut writer, first).unwrap();
    write_frame(&mut writer, second).unwrap();

    let got_first = read_frame(&mut reader).unwrap();
    let got_second = read_frame(&mut reader).unwrap();
    assert_eq!(got_first.as_slice(), first);
    assert_eq!(got_second.as_slice(), second);
}

#[test]
fn frame_split_across_two_writes_reads_back_whole() {
    let (mut writer, mut reader) = pair();
    // Header + half the payload first, then the rest: the reader must
    // reassemble across split reads rather than treating writes as frames.
    let payload: Vec<u8> = (0u8..64).collect();
    let frame = frame_bytes(&payload);
    let split = 4 + payload.len() / 2;
    writer.write_all(&frame[..split]).unwrap();
    writer.flush().unwrap();
    writer.write_all(&frame[split..]).unwrap();
    writer.flush().unwrap();

    let got = read_frame(&mut reader).unwrap();
    assert_eq!(got.as_slice(), payload.as_slice());
}

#[test]
fn frame_split_across_timed_writes_completes_only_after_second_half() {
    // Temporal split: the reader thread must stay blocked until the second
    // half arrives, then deliver the whole frame. A reader that treated
    // each write as a frame would return a truncated payload early.
    let (mut writer, mut reader) = pair();
    let payload: Vec<u8> = (0..1024u32).map(|n| (n % 251) as u8).collect();
    let frame = frame_bytes(&payload);
    let split = 4 + payload.len() / 2;

    let (tx, rx) = std::sync::mpsc::channel();
    let reader_thread = std::thread::spawn(move || {
        let _ = tx.send(read_frame(&mut reader));
    });

    writer.write_all(&frame[..split]).unwrap();
    writer.flush().unwrap();
    std::thread::sleep(Duration::from_millis(150));
    // Known limitation: this timing check can false-negative — if the
    // reader thread is not scheduled within the 150 ms window, a buggy
    // reader that would return a truncated frame late slips past the
    // Empty check below. The whole-frame equality assertion after the
    // second half is the substantive check.
    assert!(
        matches!(rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)),
        "reader must not complete before the frame is whole"
    );

    writer.write_all(&frame[split..]).unwrap();
    writer.flush().unwrap();
    let got = rx
        .recv_timeout(IO_TIMEOUT)
        .expect("reader thread result")
        .expect("complete frame reads");
    reader_thread.join().unwrap();
    assert_eq!(got.as_slice(), payload.as_slice());
}

#[test]
fn oversize_header_is_rejected_without_payload() {
    let (mut writer, mut reader) = pair();
    // Header only, declaring one byte more than the cap: `read_frame`
    // must error from the header alone, not allocate/wait for 32 MiB.
    let declaring = MAX_FRAME_BYTES.wrapping_add(1);
    writer.write_all(&declaring.to_le_bytes()).unwrap();
    writer.flush().unwrap();

    // ADR requires an error here; the ErrorKind is not specified, so
    // deliberately do not pin it (integrator need not adapt for that).
    // The rejection must come from the header alone, well under a second,
    // never from waiting for the declared 32 MiB body.
    let started = Instant::now();
    let result = read_frame(&mut reader);
    let elapsed = started.elapsed();
    assert!(result.is_err(), "oversize header must be rejected");
    assert!(
        elapsed < Duration::from_secs(1),
        "oversize header must reject promptly from the header alone, took {elapsed:?}"
    );
}

#[test]
fn oversize_payload_is_rejected_by_write_frame_without_writing() {
    // The write side mirrors the read side: a payload one byte over the
    // cap is refused before anything hits the socket, so the connection
    // stays framed and the next valid frame reads back cleanly.
    let (mut writer, mut reader) = pair();
    let big = vec![0u8; MAX_FRAME_BYTES as usize + 1];

    let started = Instant::now();
    let result = write_frame(&mut writer, &big);
    let elapsed = started.elapsed();
    assert!(result.is_err(), "oversize payload must be rejected on write");
    assert!(
        elapsed < Duration::from_secs(1),
        "oversize write must reject promptly before writing, took {elapsed:?}"
    );

    let payload: &[u8] = b"after-oversize";
    write_frame(&mut writer, payload).unwrap();
    assert_eq!(read_frame(&mut reader).unwrap().as_slice(), payload);
}

#[test]
fn zero_length_frame_is_rejected_by_envelope_decode() {
    // The real `read_frame` accepts a zero-length payload as an empty
    // frame; the empty payload is not valid envelope JSON, so the typed
    // reader must reject it (framing stays in sync either way).
    let (mut writer, mut reader) = pair();
    writer.write_all(&0u32.to_le_bytes()).unwrap();
    writer.flush().unwrap();

    assert!(read_envelope::<ServerMsg>(&mut reader).is_err());
}

#[test]
fn probe_without_daemon_socket_is_absent_and_prompt() {
    // Skip when a real daemon socket is present (e.g. tests run from a
    // data directory with a daemon alive): Absent is not expected then.
    let endpoint = daemon_endpoint();
    if endpoint.exists() {
        eprintln!("skipping probe test: daemon socket exists at {endpoint:?}");
        return;
    }
    // No daemon socket is bound by this test (and none exists in the repo
    // root cwd), so the probe must report Absent rather than hanging or
    // connecting. Short timeout per spec; correct probes also return
    // immediately when the socket file does not exist.
    let started = Instant::now();
    let result = probe_daemon(Duration::from_millis(250), None, false);
    // TOCTOU: a daemon may bind the endpoint between the exists-check
    // above and this probe (or during it), making the probe legitimately
    // return Available/Busy instead of Absent. Treat that as a skip
    // (pass) rather than a spurious failure. A stale socket file likewise
    // yields a false skip, which is acceptable.
    assert!(
        matches!(result, ProbeResult::Absent) || endpoint.exists(),
        "got {result:?} with no daemon socket at {endpoint:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "probe_daemon must return promptly, took {:?}",
        started.elapsed()
    );
}

#[test]
fn daemon_endpoint_names_ipc_socket() {
    let endpoint = daemon_endpoint();
    assert_eq!(
        endpoint.file_name().and_then(|n| n.to_str()),
        Some("ctdozlite-ipc.sock"),
        "unexpected daemon endpoint: {endpoint:?}"
    );
}
