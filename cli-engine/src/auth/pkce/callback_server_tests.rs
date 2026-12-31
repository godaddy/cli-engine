use std::{net::SocketAddr, net::TcpListener, time::Duration};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    task::JoinHandle,
};

use super::callback_server::{CallbackTimeouts, MAX_LIVE_CONNECTIONS, wait_for_callback};
use crate::Result;

const OVERALL_TIMEOUT: Duration = Duration::from_secs(30);

fn timeouts(per_connection: Duration) -> CallbackTimeouts {
    CallbackTimeouts {
        overall: OVERALL_TIMEOUT,
        per_connection,
    }
}

/// Starts `wait_for_callback` on an ephemeral loopback port.
fn start(connection_timeout: Duration) -> (SocketAddr, JoinHandle<Result<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let waiter = tokio::spawn(wait_for_callback(
        listener,
        "s1",
        "/callback",
        timeouts(connection_timeout),
    ));
    (addr, waiter)
}

async fn get(addr: SocketAddr, target: &str) -> String {
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    let request = format!("GET {target} HTTP/1.1\r\nHost: localhost\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .await
        .expect("send request");
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .await
        .expect("read response");
    response
}

/// Waits up to `within` for the server to close `stream`.
async fn closed_within(stream: &mut TcpStream, within: Duration) -> bool {
    let mut byte = [0_u8; 1];
    matches!(
        tokio::time::timeout(within, stream.read(&mut byte)).await,
        Ok(Ok(0) | Err(_))
    )
}

#[tokio::test]
async fn returns_code_for_matching_state() {
    let (addr, waiter) = start(CallbackTimeouts::DEFAULT.per_connection);

    let response = get(addr, "/callback?code=abc&state=s1").await;

    assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
    assert_eq!(waiter.await.expect("join").expect("code"), "abc");
}

#[tokio::test]
async fn wrong_path_and_wrong_state_do_not_end_the_flow() {
    let (addr, waiter) = start(CallbackTimeouts::DEFAULT.per_connection);

    assert!(
        get(addr, "/other?code=x&state=s1")
            .await
            .starts_with("HTTP/1.1 404")
    );
    assert!(
        get(addr, "/callback?code=x&state=nope")
            .await
            .starts_with("HTTP/1.1 400")
    );
    get(addr, "/callback?code=abc&state=s1").await;

    assert_eq!(waiter.await.expect("join").expect("code"), "abc");
}

/// An idle connection (a local process, or a browser preconnect, that never
/// sends a request) must not block the browser's real callback.
#[tokio::test]
async fn idle_connections_do_not_block_the_real_callback() {
    let (addr, waiter) = start(CallbackTimeouts::DEFAULT.per_connection);
    let mut idle = Vec::new();
    for _ in 0..8 {
        idle.push(TcpStream::connect(addr).await.expect("idle connect"));
    }

    let response = tokio::time::timeout(
        Duration::from_secs(2),
        get(addr, "/callback?code=abc&state=s1"),
    )
    .await
    .expect("real callback was served while idle connections were open");

    assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
    assert_eq!(waiter.await.expect("join").expect("code"), "abc");
    drop(idle);
}

/// An idle connection is closed once its own deadline passes, long before the
/// overall callback timeout.
#[tokio::test]
async fn idle_connection_is_closed_after_the_connection_timeout() {
    let (addr, waiter) = start(Duration::from_millis(200));
    let mut idle = TcpStream::connect(addr).await.expect("idle connect");

    assert!(closed_within(&mut idle, Duration::from_secs(2)).await);

    let response = get(addr, "/callback?code=abc&state=s1").await;
    assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
    assert_eq!(waiter.await.expect("join").expect("code"), "abc");
}

/// Past the connection cap the oldest idle connection is evicted rather than
/// left to pin a file descriptor until its timeout, and the real callback is
/// still served. The connection timeout is far longer than the assertion
/// window, so a close inside it can only be an eviction.
#[tokio::test]
async fn idle_flood_past_the_cap_evicts_the_oldest_connection() {
    let (addr, waiter) = start(OVERALL_TIMEOUT);
    let mut idle = Vec::new();
    for _ in 0..=MAX_LIVE_CONNECTIONS {
        idle.push(TcpStream::connect(addr).await.expect("idle connect"));
    }

    assert!(
        closed_within(&mut idle[0], Duration::from_secs(2)).await,
        "oldest idle connection was not evicted"
    );

    let response = tokio::time::timeout(
        Duration::from_secs(2),
        get(addr, "/callback?code=abc&state=s1"),
    )
    .await
    .expect("real callback was served during the flood");
    assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
    assert_eq!(waiter.await.expect("join").expect("code"), "abc");
    drop(idle);
}

#[tokio::test]
async fn times_out_when_no_callback_arrives() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");

    let err = wait_for_callback(
        listener,
        "s1",
        "/callback",
        CallbackTimeouts {
            overall: Duration::from_millis(100),
            ..CallbackTimeouts::DEFAULT
        },
    )
    .await
    .expect_err("should time out");

    assert!(err.to_string().contains("timed out"), "{err}");
}
