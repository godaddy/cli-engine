use std::{net::TcpListener, time::Duration};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};

use super::callback_server::wait_for_callback;

const OVERALL_TIMEOUT: Duration = Duration::from_secs(30);

fn bind() -> (TcpListener, std::net::SocketAddr) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    (listener, addr)
}

async fn get(addr: std::net::SocketAddr, target: &str) -> String {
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

#[tokio::test]
async fn returns_code_for_matching_state() {
    let (listener, addr) = bind();
    let waiter = tokio::spawn(wait_for_callback(
        listener,
        "s1",
        "/callback",
        OVERALL_TIMEOUT,
    ));

    let response = get(addr, "/callback?code=abc&state=s1").await;

    assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
    assert_eq!(waiter.await.expect("join").expect("code"), "abc");
}

#[tokio::test]
async fn wrong_path_and_wrong_state_do_not_end_the_flow() {
    let (listener, addr) = bind();
    let waiter = tokio::spawn(wait_for_callback(
        listener,
        "s1",
        "/callback",
        OVERALL_TIMEOUT,
    ));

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
    let (listener, addr) = bind();
    let waiter = tokio::spawn(wait_for_callback(
        listener,
        "s1",
        "/callback",
        OVERALL_TIMEOUT,
    ));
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

#[tokio::test]
async fn times_out_when_no_callback_arrives() {
    let (listener, _addr) = bind();

    let err = wait_for_callback(listener, "s1", "/callback", Duration::from_millis(100))
        .await
        .expect_err("should time out");

    assert!(err.to_string().contains("timed out"), "{err}");
}
