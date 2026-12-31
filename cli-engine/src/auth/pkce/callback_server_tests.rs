use std::{net::SocketAddr, net::TcpListener, time::Duration};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    task::JoinHandle,
};

use super::{
    callback_server::{
        CallbackTimeouts, MAX_DISCARDED_BYTES, MAX_LIVE_CONNECTIONS, discard_buffered,
        wait_for_callback,
    },
    issuer::IssuerCheck,
};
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
    start_checking(connection_timeout, None)
}

/// [`start`], also checking the response's `iss` against `issuer`.
fn start_checking(
    connection_timeout: Duration,
    issuer: Option<IssuerCheck>,
) -> (SocketAddr, JoinHandle<Result<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let waiter = tokio::spawn(async move {
        wait_for_callback(
            listener,
            "s1",
            "/callback",
            issuer.as_ref(),
            timeouts(connection_timeout),
        )
        .await
    });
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
        None,
        CallbackTimeouts {
            overall: Duration::from_millis(100),
            ..CallbackTimeouts::DEFAULT
        },
    )
    .await
    .expect_err("should time out");

    assert!(err.to_string().contains("timed out"), "{err}");
}

// ---------------------------------------------------------------------------
// The `iss` parameter (RFC 9207)
// ---------------------------------------------------------------------------

const ISSUER: &str = "https://oauth.example.com";

fn check(required: bool) -> Option<IssuerCheck> {
    Some(if required {
        IssuerCheck::required(ISSUER)
    } else {
        IssuerCheck::if_present(ISSUER)
    })
}

/// Sends `target` to a server checking `iss`, and returns the HTTP response and
/// how the flow ended.
async fn callback_with_issuer(
    required: bool,
    target: &str,
) -> (String, std::result::Result<String, String>) {
    let (addr, waiter) = start_checking(CallbackTimeouts::DEFAULT.per_connection, check(required));
    let response = get(addr, target).await;
    let outcome = waiter.await.expect("join").map_err(|err| err.to_string());
    (response, outcome)
}

#[tokio::test]
async fn a_matching_issuer_returns_the_code() {
    for required in [true, false] {
        let (response, outcome) = callback_with_issuer(
            required,
            "/callback?code=abc&state=s1&iss=https%3A%2F%2Foauth.example.com",
        )
        .await;

        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
        assert_eq!(outcome.expect("code"), "abc");
    }
}

#[tokio::test]
async fn a_different_issuer_ends_the_flow_with_an_error_and_no_code() {
    for required in [true, false] {
        let (response, outcome) = callback_with_issuer(
            required,
            "/callback?code=abc&state=s1&iss=https%3A%2F%2Fevil.example.net",
        )
        .await;

        assert!(response.starts_with("HTTP/1.1 400"), "{response}");
        let err = outcome.expect_err("mix-up must fail the login");
        assert!(err.contains("different issuer"), "{err}");
        assert!(!err.contains("evil.example.net"), "{err}");
    }
}

#[tokio::test]
async fn a_missing_issuer_fails_only_when_the_server_is_known_to_send_it() {
    let target = "/callback?code=abc&state=s1";

    let (response, outcome) = callback_with_issuer(true, target).await;
    assert!(response.starts_with("HTTP/1.1 400"), "{response}");
    assert!(outcome.expect_err("required").contains("no issuer"));

    let (response, outcome) = callback_with_issuer(false, target).await;
    assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
    assert_eq!(outcome.expect("code"), "abc");
}

#[tokio::test]
async fn a_repeated_issuer_fails_even_when_both_match() {
    let (_, outcome) = callback_with_issuer(
        false,
        "/callback?code=abc&state=s1&iss=https%3A%2F%2Foauth.example.com&iss=https%3A%2F%2Foauth.example.com",
    )
    .await;

    assert!(outcome.expect_err("repeated").contains("more than one"));
}

/// Without a check the parameter is ignored, as before.
#[tokio::test]
async fn no_check_ignores_whatever_issuer_arrives() {
    let (addr, waiter) = start(CallbackTimeouts::DEFAULT.per_connection);

    get(
        addr,
        "/callback?code=abc&state=s1&iss=https%3A%2F%2Fevil.example.net",
    )
    .await;

    assert_eq!(waiter.await.expect("join").expect("code"), "abc");
}

/// Only a response carrying our `state` can fail the login: a request without it
/// (a stray local connection) must not be able to end the flow by sending a bad
/// `iss`, or anything on the machine could cancel a login.
#[tokio::test]
async fn a_bad_issuer_without_our_state_does_not_end_the_flow() {
    let (addr, waiter) = start_checking(CallbackTimeouts::DEFAULT.per_connection, check(true));

    let response = get(
        addr,
        "/callback?code=x&state=nope&iss=https%3A%2F%2Fevil.example.net",
    )
    .await;
    assert!(response.starts_with("HTTP/1.1 400"), "{response}");
    get(
        addr,
        "/callback?code=abc&state=s1&iss=https%3A%2F%2Foauth.example.com",
    )
    .await;

    assert_eq!(waiter.await.expect("join").expect("code"), "abc");
}

// ---------------------------------------------------------------------------
// Reading the whole request line
// ---------------------------------------------------------------------------

/// Sends `parts` as separate writes with a pause between them, so the server sees
/// them as separate reads, and returns the response.
async fn get_in_parts(addr: SocketAddr, parts: &[&str]) -> String {
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    for part in parts {
        stream.write_all(part.as_bytes()).await.expect("send part");
        stream.flush().await.expect("flush");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .await
        .expect("read response");
    response
}

/// A callback whose `iss` has not arrived when the `state` and `code` have must
/// wait for it, not fail a required-issuer check on the prefix.
#[tokio::test]
async fn a_request_split_across_segments_is_judged_whole() {
    let (addr, waiter) = start_checking(CallbackTimeouts::DEFAULT.per_connection, check(true));

    let response = get_in_parts(
        addr,
        &[
            "GET /callback?code=abc&state=s1",
            "&iss=https%3A%2F%2Foauth.example.com HTTP/1.1\r\n",
            "Host: localhost\r\n\r\n",
        ],
    )
    .await;

    assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
    assert_eq!(waiter.await.expect("join").expect("code"), "abc");
}

/// A second `iss` past what a fixed-size read would have seen is still found.
#[tokio::test]
async fn a_repeated_issuer_past_the_first_few_kilobytes_is_still_rejected() {
    let padding = "p".repeat(5000);
    let target = format!(
        "/callback?code=abc&state=s1&iss=https%3A%2F%2Foauth.example.com&pad={padding}\
         &iss=https%3A%2F%2Foauth.example.com"
    );

    let (response, outcome) = callback_with_issuer(true, &target).await;

    assert!(response.starts_with("HTTP/1.1 400"), "{response}");
    assert!(outcome.expect_err("repeated").contains("more than one"));
}

/// An oversized line is refused outright, and does not end the flow.
#[tokio::test]
async fn an_oversized_request_line_is_refused_and_the_flow_continues() {
    let (addr, waiter) = start_checking(CallbackTimeouts::DEFAULT.per_connection, check(true));
    let padding = "p".repeat(9000);

    let response = get(addr, &format!("/callback?code=abc&state=s1&pad={padding}")).await;
    assert!(response.starts_with("HTTP/1.1 414"), "{response}");
    get(
        addr,
        "/callback?code=abc&state=s1&iss=https%3A%2F%2Foauth.example.com",
    )
    .await;

    assert_eq!(waiter.await.expect("join").expect("code"), "abc");
}

/// A client that sends part of a line and stalls is dropped at the connection
/// deadline and cannot hold up the real callback.
#[tokio::test]
async fn an_unfinished_request_line_is_dropped_at_the_connection_deadline() {
    let (addr, waiter) = start_checking(Duration::from_millis(200), check(true));
    let mut stalled = TcpStream::connect(addr).await.expect("connect");
    stalled
        .write_all(b"GET /callback?code=abc&state=s1")
        .await
        .expect("partial request");

    assert!(closed_within(&mut stalled, Duration::from_secs(2)).await);
    get(
        addr,
        "/callback?code=abc&state=s1&iss=https%3A%2F%2Foauth.example.com",
    )
    .await;

    assert_eq!(waiter.await.expect("join").expect("code"), "abc");
}

/// Draining what a peer has already sent stops at a budget: the loop has no await
/// point, so one that kept going while the peer kept writing could not be cut short
/// by the connection timeout. More than the budget is already buffered here, and
/// the rest must be left unread.
#[tokio::test]
async fn discarding_buffered_bytes_stops_at_a_budget() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let mut client = TcpStream::connect(listener.local_addr().expect("addr"))
        .await
        .expect("connect");
    let (server, _) = listener.accept().await.expect("accept");
    client
        .write_all(&vec![b'x'; 4 * MAX_DISCARDED_BYTES])
        .await
        .expect("send");
    tokio::time::sleep(Duration::from_millis(200)).await;

    discard_buffered(&server);

    let mut rest = [0_u8; 1024];
    assert!(
        matches!(server.try_read(&mut rest), Ok(n) if n > 0),
        "everything buffered was discarded, so the drain has no bound"
    );
}
