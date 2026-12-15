//! Silence-watchdog integration tests against a loopback tungstenite server.
//!
//! A server that accepts and then sends nothing must make the client close the
//! connection and reconnect; a server that keeps sending frames must keep the
//! connection alive past several watchdog windows. Everything is driven by
//! injected short intervals and channel events, never by wall-clock asserts.

use std::net::SocketAddr;
use std::time::Duration;

use futures_util::SinkExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message;
use zalo_rust::session::Session;
use zalo_rust::socket::{self, SocketOptions};

/// Injected ping interval: the watchdog window is 3x this (3s), far below any
/// production timing but wide enough that scheduling jitter cannot trip it.
/// The test never asserts exact wall-clock values.
const TEST_PING_INTERVAL: Duration = Duration::from_secs(1);

/// Generous upper bound for channel-synchronized events; not a timing assertion.
const EVENT_TIMEOUT: Duration = Duration::from_secs(30);

fn test_session(addr: SocketAddr) -> Session {
    let mut sess = Session::new(false, false, false).expect("session");
    sess.domains.ws = vec![format!("ws://{addr}")];
    sess
}

/// Accept loop for one test server: forwards every accepted loopback stream.
fn spawn_accept_loop(listener: TcpListener, streams: mpsc::UnboundedSender<TcpStream>) {
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            if streams.send(stream).is_err() {
                return;
            }
        }
    });
}

#[tokio::test]
async fn silent_server_triggers_watchdog_reconnect() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let (streams_tx, mut streams_rx) = mpsc::unbounded_channel();
    spawn_accept_loop(listener, streams_tx);

    let rx = socket::spawn_with_options(
        test_session(addr),
        SocketOptions {
            ping_interval: Some(TEST_PING_INTERVAL),
        },
    );

    let first = timeout(EVENT_TIMEOUT, streams_rx.recv())
        .await
        .expect("first connection")
        .expect("stream");
    let _first_ws = accept_async(first).await.expect("handshake");

    let second = timeout(EVENT_TIMEOUT, streams_rx.recv())
        .await
        .expect("watchdog must close the silent connection and reconnect")
        .expect("stream");
    let _second_ws = accept_async(second).await.expect("handshake");

    drop(rx);
}

#[tokio::test]
async fn inbound_frames_keep_the_connection_past_deadline() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let (streams_tx, mut streams_rx) = mpsc::unbounded_channel();
    spawn_accept_loop(listener, streams_tx);

    let rx = socket::spawn_with_options(
        test_session(addr),
        SocketOptions {
            ping_interval: Some(TEST_PING_INTERVAL),
        },
    );

    let first = timeout(EVENT_TIMEOUT, streams_rx.recv())
        .await
        .expect("first connection")
        .expect("stream");
    let mut ws = accept_async(first).await.expect("handshake");

    let (sent_tx, mut sent_rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut sent = 0u32;
        for _ in 0..20 {
            if ws.send(Message::Text("keepalive".into())).await.is_err() {
                break;
            }
            sent += 1;
            tokio::time::sleep(TEST_PING_INTERVAL / 4).await;
        }
        let _ = sent_tx.send(sent);
        futures_util::future::pending::<()>().await;
    });

    let sent = timeout(EVENT_TIMEOUT, sent_rx.recv())
        .await
        .expect("streaming phase")
        .expect("send count");
    assert_eq!(
        sent, 20,
        "inbound frames must keep the connection alive past several watchdog windows"
    );

    let second = timeout(EVENT_TIMEOUT, streams_rx.recv())
        .await
        .expect("watchdog must reconnect once the server goes silent")
        .expect("stream");
    let _second_ws = accept_async(second).await.expect("handshake");

    drop(rx);
}
