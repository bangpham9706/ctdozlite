//! Two-process IPC integration tests (milestone 1, ADR 0005 frozen protocol):
//! length-prefix framing over a Unix socket pair and daemon probing.
//!
//! ASSUMED PUBLIC SURFACE (integrator: adapt this file if the real
//! `feat/ipc-viewer` transport differs — every item below is an assumption
//! about signatures the ADR names but does not spell out):
//! - `write_frame(&mut impl Write, payload: &[u8]) -> io::Result<()>`
//! - `read_frame(&mut impl Read) -> io::Result<Option<Vec<u8>>>`
//!   (`None` = clean EOF at a frame boundary)
//! - `probe_daemon(timeout: Duration) -> ProbeResult` (ADR spells this one)
//! - `daemon_endpoint() -> PathBuf` (ADR: path relative to cwd, file name
//!   `ctdozlite-ipc.sock`; if the real API returns an enum/`Result`, match
//!   or unwrap in `daemon_endpoint_names_ipc_socket` only)
//! - `MAX_FRAME_BYTES: u32` (ADR spells this one)
//! The `ipc` module must be `pub` from the lib crate (`zalo_rust::ipc`);
//! as of the base commit `src/lib.rs` declares no `ipc` module at all.
//!
//! No daemon is bound, no network is touched, and nothing here reads or
//! writes the real user data dir: `probe_daemon` only looks for
//! `ctdozlite-ipc.sock` relative to the test process cwd (the repo root
//! under `cargo test`, where no such socket exists).
#![cfg(unix)]

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use zalo_rust::ipc::{
    daemon_endpoint, probe_daemon, read_frame, write_frame, ProbeResult, MAX_FRAME_BYTES,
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
    assert_eq!(got_first.as_deref(), Some(first));
    assert_eq!(got_second.as_deref(), Some(second));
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
    assert_eq!(got.as_deref(), Some(payload.as_slice()));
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
    assert!(read_frame(&mut reader).is_err());
}

#[test]
fn zero_length_header_is_rejected() {
    let (mut writer, mut reader) = pair();
    writer.write_all(&0u32.to_le_bytes()).unwrap();
    writer.flush().unwrap();

    assert!(read_frame(&mut reader).is_err());
}

#[test]
fn probe_without_daemon_socket_is_absent_and_prompt() {
    // No daemon socket is bound by this test (and none exists in the repo
    // root cwd), so the probe must report Absent rather than hanging or
    // connecting. Short timeout per spec; correct probes also return
    // immediately when the socket file does not exist.
    let started = Instant::now();
    let result = probe_daemon(Duration::from_millis(250));
    assert!(matches!(result, ProbeResult::Absent), "got {result:?}");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "probe_daemon must return promptly, took {:?}",
        started.elapsed()
    );
}

#[test]
fn daemon_endpoint_names_ipc_socket() {
    // Assumes `daemon_endpoint() -> PathBuf` (see module docs); if the
    // real API returns an enum, match that enum here instead.
    let endpoint = daemon_endpoint();
    assert_eq!(
        endpoint.file_name().and_then(|n| n.to_str()),
        Some("ctdozlite-ipc.sock"),
        "unexpected daemon endpoint: {endpoint:?}"
    );
}
