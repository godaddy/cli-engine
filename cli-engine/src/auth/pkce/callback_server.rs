use std::{collections::VecDeque, io::Write, net::TcpListener, sync::Arc, time::Duration};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use rand::Rng;
use sha2::{Digest, Sha256};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    task::{AbortHandle, JoinSet},
};

use super::issuer::IssuerCheck;
use crate::{Result, error::CliCoreError};

pub(super) fn emit_browser_login_prompt(url: &url::Url) {
    let mut stderr = std::io::stderr().lock();
    drop(writeln!(stderr, "Opening browser for authentication…"));
    drop(writeln!(
        stderr,
        "If the browser does not open, visit:\n  {url}"
    ));
}

// Printed once the OAuth token is in hand, so a caller who goes on to run a
// long-running command (e.g. a purchase) doesn't mistake that work for the
// browser flow still being pending. See DEVEX-892 / GDDEVPLAT-64.
pub(super) fn emit_auth_complete_message() {
    let mut stderr = std::io::stderr().lock();
    drop(writeln!(stderr, "Authentication complete."));
}

/// Generates a PKCE code verifier and SHA-256 code challenge.
pub(super) fn pkce_challenge() -> (String, String) {
    let bytes: [u8; 32] = rand::rng().random();
    let verifier = URL_SAFE_NO_PAD.encode(bytes);
    let hash = Sha256::digest(verifier.as_bytes());
    let challenge = URL_SAFE_NO_PAD.encode(hash);
    (verifier, challenge)
}

/// Generates a random OAuth state parameter.
pub(super) fn random_state() -> String {
    let bytes: [u8; 16] = rand::rng().random();
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Generates a random OIDC nonce for the authorization request.
///
/// Sent as the `nonce` authorization parameter and checked (see
/// `verify_id_token_nonce` in `super`) against the returned id_token's own
/// `nonce` claim, binding that token to *this* authorization request rather
/// than one replayed or substituted from elsewhere.
pub(super) fn random_nonce() -> String {
    let bytes: [u8; 16] = rand::rng().random();
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Deadlines for [`wait_for_callback`].
#[derive(Debug, Clone, Copy)]
pub(super) struct CallbackTimeouts {
    /// How long the whole login waits for the browser to complete the redirect.
    pub(super) overall: Duration,
    /// Upper bound on how long a single accepted connection may take to send
    /// its request and receive our response. A browser sends the redirect
    /// request immediately after connecting, so this only ever trips on idle
    /// sockets.
    pub(super) per_connection: Duration,
}

impl CallbackTimeouts {
    pub(super) const DEFAULT: Self = Self {
        overall: Duration::from_secs(120),
        per_connection: Duration::from_secs(5),
    };
}

/// Cap on simultaneously served connections, so a flood of idle sockets cannot
/// exhaust the process's file descriptors. At the cap the oldest connection is
/// evicted: the browser's real callback is always the newest one.
pub(super) const MAX_LIVE_CONNECTIONS: usize = 64;

/// Waits for the OAuth callback on the given listener, validates state and path,
/// and, when `issuer` is given, the response's `iss` parameter (RFC 9207).
///
/// Each accepted connection is served on its own task so that stray or
/// deliberately idle connections (port scanners, browser preconnects, a local
/// process holding the port open) cannot delay the browser's real callback,
/// and each is dropped after [`CallbackTimeouts::per_connection`], with at most
/// [`MAX_LIVE_CONNECTIONS`] live at once. Uses async I/O so the
/// future is properly cancelled on Ctrl+C; dropping it aborts in-flight tasks.
pub(super) async fn wait_for_callback(
    listener: TcpListener,
    expected_state: &str,
    expected_path: &str,
    issuer: Option<&IssuerCheck>,
    timeouts: CallbackTimeouts,
) -> Result<String> {
    listener
        .set_nonblocking(true)
        .map_err(|err| CliCoreError::message(format!("callback server setup failed: {err}")))?;
    let listener = tokio::net::TcpListener::from_std(listener)
        .map_err(|err| CliCoreError::message(format!("callback server setup failed: {err}")))?;

    let expected_state: Arc<str> = Arc::from(expected_state);
    let expected_path: Arc<str> = Arc::from(expected_path);
    let issuer: Option<Arc<IssuerCheck>> = issuer.cloned().map(Arc::new);
    let result = tokio::time::timeout(timeouts.overall, async move {
        let mut connections = JoinSet::new();
        let slots = Arc::new(Semaphore::new(MAX_LIVE_CONNECTIONS));
        let mut oldest_first: VecDeque<AbortHandle> = VecDeque::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => match accepted {
                    Ok((stream, _)) => {
                        let Some(permit) = claim_slot(&slots, &mut oldest_first).await else {
                            continue;
                        };
                        let state = Arc::clone(&expected_state);
                        let path = Arc::clone(&expected_path);
                        let issuer = issuer.clone();
                        oldest_first.push_back(connections.spawn(async move {
                            let outcome = tokio::time::timeout(
                                timeouts.per_connection,
                                serve_connection(stream, &state, &path, issuer.as_deref()),
                            )
                            .await
                            .unwrap_or(None);
                            drop(permit);
                            outcome
                        }));
                    }
                    Err(_) => {
                        // Back off before retrying so a persistent accept failure
                        // (e.g. file-descriptor exhaustion) cannot spin the CPU until
                        // the timeout fires. The sleep is an await point, so Ctrl+C
                        // still cancels the flow promptly.
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                },
                // Disabled while the set is empty (`join_next` yields `None`).
                Some(joined) = connections.join_next() => {
                    if let Ok(Some(outcome)) = joined {
                        return outcome;
                    }
                }
            }
        }
    })
    .await;

    match result {
        Ok(inner) => inner,
        Err(_) => Err(CliCoreError::message(
            "timed out waiting for OAuth callback",
        )),
    }
}

/// Reserves a connection slot, evicting the oldest live connection when all
/// slots are taken. Aborting a task drops its stream and permit, which frees
/// the slot the final `acquire_owned` waits on.
async fn claim_slot(
    slots: &Arc<Semaphore>,
    oldest_first: &mut VecDeque<AbortHandle>,
) -> Option<OwnedSemaphorePermit> {
    // Drop every finished handle, not just those at the front: an idle connection
    // at the front would otherwise let finished ones pile up behind it.
    oldest_first.retain(|handle| !handle.is_finished());
    if let Ok(permit) = Arc::clone(slots).try_acquire_owned() {
        return Some(permit);
    }
    if let Some(oldest) = oldest_first.pop_front() {
        oldest.abort();
    }
    // Only fails if the semaphore is closed, which never happens here.
    Arc::clone(slots).acquire_owned().await.ok()
}

/// Serves one connection. Returns `Some` only for a request carrying the
/// expected `state`, which ends the flow; anything else (wrong path, wrong
/// state, unreadable request) returns `None` so the caller keeps listening.
///
/// A matching `state` with an unacceptable `iss` ends the flow with an error
/// instead: the state shows this is the response to our request, so it is not
/// a stray connection to wait past.
async fn serve_connection(
    mut stream: tokio::net::TcpStream,
    expected_state: &str,
    expected_path: &str,
    issuer: Option<&IssuerCheck>,
) -> Option<Result<String>> {
    use tokio::io::AsyncWriteExt;

    let request = read_request_line(&mut stream).await?;

    if extract_request_path(&request).as_deref() != Some(expected_path) {
        drop(
            stream
                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                .await,
        );
        return None;
    }

    let code = extract_query_param(&request, "code");
    let state = extract_query_param(&request, "state");
    let issuer_problem = issuer
        .filter(|_| state.as_deref() == Some(expected_state))
        .and_then(|check| check.verify(&extract_query_values(&request, "iss")).err());

    let html_response =
        if state.as_deref() == Some(expected_state) && code.is_some() && issuer_problem.is_none() {
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n\
         <html><body>Authentication successful. You may close this window.</body></html>"
        } else {
            "HTTP/1.1 400 Bad Request\r\nContent-Type: text/html\r\n\r\n\
         <html><body>Authentication failed. Please try again.</body></html>"
        };
    drop(stream.write_all(html_response.as_bytes()).await);

    if state.as_deref() != Some(expected_state) {
        return None;
    }
    Some(match issuer_problem {
        Some(problem) => Err(problem),
        None => code.ok_or_else(|| CliCoreError::message("no authorization code in callback")),
    })
}

/// Longest request line accepted. Real callbacks are a few hundred bytes; this
/// matches the limit common HTTP servers apply.
const MAX_REQUEST_LINE_BYTES: usize = 8 * 1024;

/// Reads from `stream` until the request line is complete.
///
/// The whole line is needed before any parameter is judged: a request split across
/// TCP segments must not fail for a parameter still in flight, and a parameter past
/// a fixed-size prefix (a second `iss`) must not hide from validation. Returns
/// `None` for a stream that closes or errors first, or whose line exceeds
/// [`MAX_REQUEST_LINE_BYTES`] (answered with 414). A client that never finishes the
/// line is bounded by the caller's per-connection deadline.
///
/// Whatever else the client has already sent (its headers) is discarded before this
/// returns: closing a socket that still holds unread data resets the connection,
/// and a browser that sees the reset may drop our response page.
async fn read_request_line(stream: &mut tokio::net::TcpStream) -> Option<String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0_u8; 1024];
    loop {
        let end = buf.iter().position(|byte| *byte == b'\n');
        if end.unwrap_or(buf.len()) > MAX_REQUEST_LINE_BYTES {
            discard_buffered(stream);
            drop(
                stream
                    .write_all(b"HTTP/1.1 414 URI Too Long\r\nContent-Length: 0\r\n\r\n")
                    .await,
            );
            return None;
        }
        if let Some(end) = end {
            discard_buffered(stream);
            return Some(String::from_utf8_lossy(&buf[..end]).into_owned());
        }
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return None,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
}

/// Most bytes [`discard_buffered`] throws away: room for any browser's headers.
pub(super) const MAX_DISCARDED_BYTES: usize = 16 * 1024;

/// Discards what the peer has already sent, without waiting for more.
///
/// Bounded, because the loop has no await point: a peer that keeps writing as fast
/// as this drains would otherwise hold the worker forever, out of reach of the
/// per-connection timeout and of task abort, which act only at await points.
pub(super) fn discard_buffered(stream: &tokio::net::TcpStream) {
    let mut scratch = [0_u8; 1024];
    let mut budget = MAX_DISCARDED_BYTES;
    while budget > 0 {
        let len = budget.min(scratch.len());
        match stream.try_read(&mut scratch[..len]) {
            Ok(n) if n > 0 => budget -= n,
            _ => break,
        }
    }
}

/// Extracts the path component from an HTTP request line (without query string).
pub(super) fn extract_request_path(request: &str) -> Option<String> {
    let line = request.lines().next()?;
    let path_with_query = line.split_whitespace().nth(1)?;
    Some(
        path_with_query
            .split_once('?')
            .map_or(path_with_query, |(p, _)| p)
            .to_owned(),
    )
}

/// Extracts a query parameter value from an HTTP request line.
pub(super) fn extract_query_param(request: &str, name: &str) -> Option<String> {
    extract_query_values(request, name).into_iter().next()
}

/// Every value of query parameter `name` in an HTTP request line, in order.
fn extract_query_values(request: &str, name: &str) -> Vec<String> {
    let query = request
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|path| path.split_once('?'))
        .map_or("", |(_, query)| query);
    url::form_urlencoded::parse(query.as_bytes())
        .filter(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
        .collect()
}
