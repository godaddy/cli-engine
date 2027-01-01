use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock, RwLock},
    time::Duration,
};

use reqwest::{StatusCode, header};
use serde_json::Value;

use super::{AuthInjector, Error, attribution::HostFilter};

mod factory;
#[cfg(test)]
mod identity_tests;
mod methods;
#[cfg(test)]
mod test_support;
mod timeouts;

pub use factory::{
    reqwest_client_builder, reqwest_client_builder_for, reqwest_client_builder_with,
};
pub use timeouts::{DEFAULT_CONNECT_TIMEOUT, DEFAULT_READ_TIMEOUT, TimeoutPolicy};

const MAX_RETRIES: usize = 3;
const BASE_BACKOFF: Duration = Duration::from_millis(500);
const BUILTIN_DEFAULT_USER_AGENT: &str = "cli/dev";

/// Process-wide outbound identity: the user-agent and any headers every
/// client should carry. One lock covers all of it so it is published together.
#[derive(Clone, Debug)]
struct ClientIdentity {
    user_agent: String,
    headers: BTreeMap<String, String>,
    scope: Option<AttributionScope>,
}

/// Restricts the identity's attribution (the user-agent tokens and the headers)
/// to destinations the CLI approved.
#[derive(Clone, Debug)]
pub(crate) struct AttributionScope {
    /// The user-agent without attribution tokens, for destinations that are
    /// not approved.
    pub(crate) plain_user_agent: String,
    pub(crate) host_filter: HostFilter,
}

static CLIENT_IDENTITY: OnceLock<RwLock<ClientIdentity>> = OnceLock::new();

fn client_identity() -> &'static RwLock<ClientIdentity> {
    CLIENT_IDENTITY.get_or_init(|| {
        RwLock::new(ClientIdentity {
            user_agent: BUILTIN_DEFAULT_USER_AGENT.to_owned(),
            headers: BTreeMap::new(),
            scope: None,
        })
    })
}

/// Sets the process-wide default user-agent for outbound requests.
///
/// Applies to subsequently created [`HttpClient`] values (those that do not set
/// their own via [`HttpClientBuilder::user_agent`]) and to the engine's other
/// outbound token traffic that reads this default — the PKCE provider's
/// token/refresh requests and the client-credentials injector. A per-client
/// user-agent still overrides it for that client.
///
/// This replaces the whole process-wide outbound identity: it also drops any
/// headers and host filter published by client attribution, so the new
/// user-agent is never paired with a previous execution's session header.
pub fn set_default_user_agent(user_agent: impl Into<String>) {
    if let Ok(mut current) = client_identity().write() {
        current.user_agent = user_agent.into();
        // The headers and scope belong to the identity this replaces; keeping
        // them would pair the new user-agent with a previous execution's
        // session hash or host policy.
        current.headers.clear();
        current.scope = None;
    }
}

/// Returns the process-wide default user-agent set via
/// [`set_default_user_agent`], or the builtin default when none was set.
///
/// This is the full user-agent, attribution tokens included, whatever the
/// destination. When the CLI restricts attribution with
/// [`AttributionConfig::with_host_filter`](super::AttributionConfig::with_host_filter),
/// send this only to hosts that policy would approve; the engine's own clients
/// apply the policy themselves.
#[must_use]
pub fn default_user_agent() -> String {
    client_identity().read().map_or_else(
        |_| BUILTIN_DEFAULT_USER_AGENT.to_owned(),
        |identity| identity.user_agent.clone(),
    )
}

/// Test helper: replaces only the process-wide default headers.
///
/// Production code publishes headers together with the user-agent through
/// [`set_client_identity`]; the engine's client attribution is the only
/// producer, which is why this is not public API.
#[cfg(test)]
pub(crate) fn set_default_headers(headers: BTreeMap<String, String>) {
    let headers = valid_headers(headers);
    if let Ok(mut current) = client_identity().write() {
        current.headers = headers;
    }
}

/// Replaces the user-agent, default headers and attribution scope under one
/// lock acquisition, so a concurrent reader never observes one app's
/// user-agent with another app's headers.
pub(crate) fn set_client_identity(
    user_agent: String,
    headers: BTreeMap<String, String>,
    scope: Option<AttributionScope>,
) {
    let headers = valid_headers(headers);
    if let Ok(mut current) = client_identity().write() {
        current.user_agent = user_agent;
        current.headers = headers;
        current.scope = scope;
    }
}

/// The user-agent and default headers to send to `url`, read under one lock
/// acquisition so the pair is always self-consistent.
///
/// Without a host filter that is the full identity. With one, it is the full
/// identity only if the filter approves `url`'s host; any other destination, or
/// `None` (the caller cannot say where it is going), gets the plain user-agent
/// and no headers.
pub(crate) fn client_identity_for(url: Option<&str>) -> (String, BTreeMap<String, String>) {
    // Copy the identity out and release the lock before running the CLI's
    // filter: a filter that re-enters this module (for example by calling
    // `set_default_user_agent`) would otherwise deadlock on the write lock.
    let Ok(identity) = client_identity().read().map(|identity| identity.clone()) else {
        return (BUILTIN_DEFAULT_USER_AGENT.to_owned(), BTreeMap::new());
    };
    if let Some(scope) = &identity.scope
        && !url
            .and_then(url_host)
            .is_some_and(|host| scope.host_filter.allows(&host))
    {
        return (scope.plain_user_agent.clone(), BTreeMap::new());
    }
    (identity.user_agent, identity.headers)
}

/// The lowercased host of `url`, or `None` when it does not parse or has none.
fn url_host(url: &str) -> Option<String> {
    reqwest::Url::parse(url)
        .ok()?
        .host_str()
        .map(str::to_ascii_lowercase)
}

/// The user-agent to send to `url`; see [`client_identity_for`].
pub(crate) fn user_agent_for(url: &str) -> String {
    client_identity_for(Some(url)).0
}

/// Keeps only entries that are valid HTTP header names with valid values, with
/// names lowercased (header names are case-insensitive, so one canonical form
/// lets later merging detect a clash).
fn valid_headers(headers: BTreeMap<String, String>) -> BTreeMap<String, String> {
    headers
        .into_iter()
        .filter(|(name, value)| {
            let valid = header::HeaderName::from_bytes(name.as_bytes()).is_ok()
                && header::HeaderValue::from_str(value).is_ok();
            if !valid {
                tracing::warn!(header = %name, "ignoring invalid default header");
            }
            valid
        })
        .map(|(name, value)| (name.to_ascii_lowercase(), value))
        .collect()
}

/// Test helper: the process-wide default headers currently published.
#[cfg(test)]
pub(crate) fn default_headers() -> BTreeMap<String, String> {
    client_identity()
        .read()
        .map(|identity| identity.headers.clone())
        .unwrap_or_default()
}

/// Serializes unit tests that mutate the process-wide default user-agent so
/// they cannot observe one another's writes. Integration tests in
/// `tests/foundation.rs` run in a separate binary and use their own lock.
#[cfg(test)]
pub(crate) static UA_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Restores the process-wide default user-agent and headers to the builtins on
/// drop, so a panicking assertion in a test that mutates them cannot leak the
/// values into later tests in this binary. Declare it after acquiring
/// [`UA_TEST_LOCK`] so the reset runs while the lock is still held.
#[cfg(test)]
pub(crate) struct RestoreDefaultUserAgent;

#[cfg(test)]
impl Drop for RestoreDefaultUserAgent {
    fn drop(&mut self) {
        set_default_user_agent(BUILTIN_DEFAULT_USER_AGENT);
        set_default_headers(BTreeMap::new());
    }
}

static DEFAULT_TRANSPORT_LOGGER: OnceLock<RwLock<Arc<dyn TransportLogger>>> = OnceLock::new();

fn default_transport_logger_lock() -> &'static RwLock<Arc<dyn TransportLogger>> {
    DEFAULT_TRANSPORT_LOGGER.get_or_init(|| RwLock::new(Arc::new(NoopTransportLogger)))
}

/// Sets the process-wide default transport logger for outbound HTTP traffic.
///
/// Applies to subsequently created [`HttpClient`] values (those that do not set
/// their own via [`HttpClientBuilder::logger`]) and to the free
/// [`super::debug_log_reqwest_request`] / [`super::debug_log_reqwest_response`]
/// helpers used by code that talks to `reqwest` directly.
///
/// The CLI installs a logger from this setter when `--debug` selects the
/// `transport` component, so command handlers get request/response diagnostics
/// without any per-command wiring. A per-client logger still overrides it for
/// that client.
pub fn set_default_transport_logger(logger: Arc<dyn TransportLogger>) {
    // Recover from a poisoned lock (a panic while a writer held it) instead of
    // silently doing nothing, which would leave a stale logger installed and
    // make `--debug transport` appear ineffective.
    let mut current = default_transport_logger_lock()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *current = logger;
}

/// Returns the process-wide default transport logger set via
/// [`set_default_transport_logger`], or a [`NoopTransportLogger`] when none was
/// set.
#[must_use]
pub fn default_transport_logger() -> Arc<dyn TransportLogger> {
    default_transport_logger_lock()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Logs a `reqwest::Request` to the process-wide default transport logger.
///
/// This is the bridge for code that talks to `reqwest` directly — bare clients
/// or progenitor-generated clients that cannot use [`HttpClient`] — so a single
/// `--debug`-controlled trace can still cover them. Captures the request method,
/// URL, headers, and in-memory body. Pairs with [`debug_log_reqwest_response`].
/// It is a no-op (no header clone or body copy) unless an enabled logger has
/// been installed via [`set_default_transport_logger`].
pub fn debug_log_reqwest_request(request: &reqwest::Request) {
    let logger = default_transport_logger();
    if !logger.enabled() {
        return;
    }
    logger.debug(&TransportLogEvent {
        message: "http request",
        fields: BTreeMap::from([
            ("method".to_owned(), request.method().as_str().to_owned()),
            ("url".to_owned(), request.url().as_str().to_owned()),
        ]),
        headers: Some(header_pairs(request.headers())),
        body: request
            .body()
            .and_then(reqwest::Body::as_bytes)
            .map(<[u8]>::to_vec),
    });
}

/// Logs an HTTP response (status, headers, body) to the process-wide default
/// transport logger.
///
/// Companion to [`debug_log_reqwest_request`] for `reqwest`-direct call sites.
/// The caller passes the already-read response body. It is a no-op (no header
/// clone or body copy) unless an enabled logger has been installed via
/// [`set_default_transport_logger`].
pub fn debug_log_reqwest_response(status: StatusCode, headers: &header::HeaderMap, body: &[u8]) {
    let logger = default_transport_logger();
    if !logger.enabled() {
        return;
    }
    logger.debug(&TransportLogEvent {
        message: "http response",
        fields: BTreeMap::from([("status".to_owned(), status.as_u16().to_string())]),
        headers: Some(header_pairs(headers)),
        body: Some(body.to_vec()),
    });
}

#[derive(serde::Deserialize)]
struct GraphQlError {
    message: String,
}

#[derive(Default, serde::Deserialize)]
struct GraphQlEnvelope {
    data: Option<Value>,
    #[serde(default)]
    errors: Vec<GraphQlError>,
}

/// Structured debug event emitted by [`TransportLogger`].
///
/// `message` and `fields` are the stable breadcrumb surface (method, url,
/// status, retry attempt). `headers` and `body` carry the raw, un-redacted
/// request or response payload when one is available; loggers that print these
/// (such as [`StderrTransportLogger`](super::StderrTransportLogger)) are
/// responsible for redacting sensitive headers.
#[derive(Clone, Debug, Default)]
pub struct TransportLogEvent {
    /// Event name such as `http request` or `retrying request`.
    pub message: &'static str,
    /// Stable event fields.
    pub fields: BTreeMap<String, String>,
    /// Raw header name/value pairs for the request or response, when known.
    pub headers: Option<Vec<(String, String)>>,
    /// Raw request or response body bytes, when captured. Streaming and
    /// byte-download responses omit this and report a `body_bytes` field
    /// instead to avoid buffering large payloads into the log.
    pub body: Option<Vec<u8>>,
}

/// Debug logger interface for transport events.
pub trait TransportLogger: Send + Sync + std::fmt::Debug {
    /// Records one debug event.
    fn debug(&self, event: &TransportLogEvent);

    /// Whether this logger records anything.
    ///
    /// Defaults to `true`. The transport checks this before capturing request
    /// and response headers/bodies, so a logger that returns `false` (such as
    /// [`NoopTransportLogger`]) keeps the common non-debug path free of those
    /// clones.
    fn enabled(&self) -> bool {
        true
    }
}

/// Logger that intentionally drops transport events.
#[derive(Clone, Debug, Default)]
pub struct NoopTransportLogger;

impl TransportLogger for NoopTransportLogger {
    fn debug(&self, _event: &TransportLogEvent) {}

    fn enabled(&self) -> bool {
        false
    }
}

/// Authenticated HTTP client for CLI command implementations.
///
/// The client covers the transport behavior command authors usually need: auth
/// injection, JSON request/response helpers, structured HTTP errors,
/// idempotent retries, ETag helpers, raw streaming helpers, multipart helpers,
/// and GraphQL envelope decoding.
#[derive(Clone, Debug)]
pub struct HttpClient {
    base: reqwest::Client,
    base_url: String,
    auth: Arc<dyn AuthInjector>,
    user_agent: String,
    /// Process-wide defaults captured at builder creation; fill in headers a
    /// request does not already carry.
    process_headers: BTreeMap<String, String>,
    /// The client's own defaults; replace a same-named request header.
    default_headers: BTreeMap<String, String>,
    logger: Arc<dyn TransportLogger>,
}

/// Builder for [`HttpClient`].
#[derive(Clone, Debug)]
pub struct HttpClientBuilder {
    base_url: String,
    auth: Arc<dyn AuthInjector>,
    user_agent: String,
    /// Process-wide default headers captured with `user_agent` in one snapshot.
    process_headers: BTreeMap<String, String>,
    default_headers: BTreeMap<String, String>,
    logger: Arc<dyn TransportLogger>,
    timeouts: TimeoutPolicy,
}

impl HttpClientBuilder {
    /// Creates a builder with a base URL and auth injector.
    ///
    /// Captures the process-wide user-agent and default headers now, as one
    /// snapshot, for this base URL: if the CLI restricted attribution with
    /// [`AttributionConfig::with_host_filter`](super::AttributionConfig::with_host_filter)
    /// and the base URL's host is not approved, the snapshot is the plain
    /// user-agent with no attribution headers. Create clients inside command
    /// handlers, which run after the `execute*` entrypoints have published the
    /// CLI's identity, not during module registration, which runs earlier.
    #[must_use]
    pub fn new(base_url: impl Into<String>, auth: Arc<dyn AuthInjector>) -> Self {
        let base_url = base_url.into();
        let (user_agent, process_headers) = client_identity_for(Some(&base_url));
        Self {
            base_url,
            auth,
            user_agent,
            process_headers,
            default_headers: BTreeMap::new(),
            logger: default_transport_logger(),
            timeouts: TimeoutPolicy::default(),
        }
    }

    /// Sets the user-agent for this client.
    #[must_use]
    pub fn user_agent(mut self, user_agent: impl Into<String>) -> Self {
        self.user_agent = user_agent.into();
        self
    }

    /// Alias for [`HttpClientBuilder::user_agent`] for migration readability.
    #[must_use]
    pub fn with_user_agent(self, user_agent: impl Into<String>) -> Self {
        self.user_agent(user_agent)
    }

    /// Sets headers sent on every request.
    ///
    /// A default fills in a header the request does not set. The one header it
    /// may replace is `Content-Type` on a non-multipart request (this is how a
    /// client opts into a vendor media type); everything the request sets
    /// itself, such as `If-Match`, wins. Defaults never duplicate a header.
    /// Names are case-insensitive. An invalid name or value fails the request.
    /// Process-wide defaults rank below these: they only fill in headers that
    /// are otherwise absent.
    #[must_use]
    pub fn default_headers(mut self, headers: BTreeMap<String, String>) -> Self {
        self.default_headers = headers;
        self
    }

    /// Alias for [`HttpClientBuilder::default_headers`] for migration readability.
    #[must_use]
    pub fn with_default_headers(self, headers: BTreeMap<String, String>) -> Self {
        self.default_headers(headers)
    }

    /// Sets the transport debug logger.
    #[must_use]
    pub fn logger(mut self, logger: Arc<dyn TransportLogger>) -> Self {
        self.logger = logger;
        self
    }

    /// Alias for [`HttpClientBuilder::logger`] for migration readability.
    #[must_use]
    pub fn with_logger(self, logger: Arc<dyn TransportLogger>) -> Self {
        self.logger(logger)
    }

    /// Sets the [`TimeoutPolicy`] for every request this client makes.
    /// Defaults to [`TimeoutPolicy::default`] (5s connect, 30s read).
    ///
    /// A client has exactly one policy. For work that needs different timeouts
    /// (for example an upload whose server responds only after the whole body
    /// arrives, which a read timeout would cut off), build another client with
    /// its own policy, such as [`TimeoutPolicy::uploads`]. The user-agent and
    /// default headers come from the process-wide identity, so they are shared
    /// across all of those clients without any extra setup.
    #[must_use]
    pub fn timeouts(mut self, timeouts: TimeoutPolicy) -> Self {
        self.timeouts = timeouts;
        self
    }

    /// Builds the client.
    #[must_use]
    pub fn build(self) -> HttpClient {
        HttpClient {
            base: factory::build_client(self.timeouts),
            base_url: self.base_url,
            auth: self.auth,
            user_agent: self.user_agent,
            process_headers: self.process_headers,
            default_headers: self.default_headers,
            logger: self.logger,
        }
    }
}

/// Converts a `reqwest` header map into owned name/value pairs for logging.
///
/// Header values that are not valid UTF-8 are rendered as a byte-count
/// placeholder rather than dropped, so the trace still shows the header exists.
fn header_pairs(headers: &header::HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(name, value)| {
            let value = value.to_str().map_or_else(
                |_| format!("<{} non-utf8 bytes>", value.as_bytes().len()),
                str::to_owned,
            );
            (name.as_str().to_owned(), value)
        })
        .collect()
}

/// Converts a non-success HTTP response into the shared transport error shape.
///
/// If the response body already contains an API-style error document, the
/// service message is preserved and the HTTP status is normalized into the
/// error code. Otherwise the method, path, status, and response body are folded
/// into a readable fallback message.
pub async fn parse_error_response(response: reqwest::Response, method: &str, path: &str) -> Error {
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    parse_error_body(status, &body, method, path)
}

fn parse_error_body(status: StatusCode, body: &str, method: &str, path: &str) -> Error {
    if let Ok(mut api_error) = serde_json::from_str::<Error>(body)
        && !api_error.message.is_empty()
    {
        api_error.code = format!("HTTP_{}", status.as_u16());
        return api_error;
    }
    Error {
        code: format!("HTTP_{}", status.as_u16()),
        message: format!("{} {}: {} {}", method, path, status.as_u16(), body),
        system: String::new(),
        request_id: String::new(),
    }
}

fn retryable_status(method: reqwest::Method, status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || (status.is_server_error() && is_idempotent(&method))
}

fn is_idempotent(method: &reqwest::Method) -> bool {
    matches!(
        *method,
        reqwest::Method::GET | reqwest::Method::HEAD | reqwest::Method::DELETE
    )
}
