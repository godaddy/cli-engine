//! Host-filtered attribution: which destinations receive the attributed
//! identity and which get the plain user-agent.

use std::{collections::BTreeMap, sync::Arc};

use super::{
    AttributionScope, RestoreDefaultUserAgent, TimeoutPolicy, UA_TEST_LOCK, client_identity_for,
    reqwest_client_builder_for, reqwest_client_builder_with, set_client_identity,
    set_default_user_agent, test_support::serve_once,
};
use crate::transport::{AttributionConfig, HttpClientBuilder, NoopInjector};

const FULL_UA: &str = "app/1 mode/agent agent/claude-code";
const PLAIN_UA: &str = "app/1";
const SESSION: &str = "0123456789abcdef";

/// Publishes the attributed identity with a filter that approves `allowed`
/// hosts. Hold [`UA_TEST_LOCK`] and a [`RestoreDefaultUserAgent`] around it.
fn publish_filtered(allowed: &'static [&'static str]) {
    let filter = AttributionConfig::new()
        .with_host_filter(move |host| allowed.contains(&host))
        .host_filter()
        .expect("filter configured");
    set_client_identity(
        FULL_UA.to_owned(),
        BTreeMap::from([("x-client-session-id".to_owned(), SESSION.to_owned())]),
        Some(AttributionScope {
            plain_user_agent: PLAIN_UA.to_owned(),
            host_filter: filter,
        }),
    );
}

/// Asserts what a request head carried: the user-agent exactly once, and the
/// session header only if `attributed`.
fn assert_identity(head: &str, user_agent: &str, attributed: bool) {
    let head = head.to_lowercase();
    assert_eq!(head.matches("user-agent:").count(), 1, "{head}");
    assert!(
        head.contains(&format!("user-agent: {user_agent}\r")),
        "{head}"
    );
    assert_eq!(
        head.contains(&format!("x-client-session-id: {SESSION}")),
        attributed,
        "{head}"
    );
}

#[tokio::test]
async fn reqwest_builder_for_an_approved_host_sends_the_full_identity() {
    let (url, server) = serve_once();
    let client = {
        let _guard = UA_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _restore = RestoreDefaultUserAgent;
        publish_filtered(&["127.0.0.1"]);
        reqwest_client_builder_for(&url, TimeoutPolicy::default())
            .build()
            .expect("client builds")
    };

    client.get(&url).send().await.expect("request succeeds");

    assert_identity(&server.join().expect("server thread"), FULL_UA, true);
}

#[tokio::test]
async fn reqwest_builder_for_an_unapproved_host_sends_only_the_plain_user_agent() {
    let (url, server) = serve_once();
    let client = {
        let _guard = UA_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _restore = RestoreDefaultUserAgent;
        publish_filtered(&["api.example.com"]);
        reqwest_client_builder_for(&url, TimeoutPolicy::default())
            .build()
            .expect("client builds")
    };

    client.get(&url).send().await.expect("request succeeds");

    assert_identity(&server.join().expect("server thread"), PLAIN_UA, false);
}

/// With a filter configured, a builder that names no destination cannot be
/// shown to be approved, so it carries no attribution.
#[tokio::test]
async fn reqwest_builder_without_a_destination_is_unattributed_under_a_filter() {
    let (url, server) = serve_once();
    let client = {
        let _guard = UA_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _restore = RestoreDefaultUserAgent;
        publish_filtered(&["127.0.0.1"]);
        reqwest_client_builder_with(TimeoutPolicy::default())
            .build()
            .expect("client builds")
    };

    client.get(&url).send().await.expect("request succeeds");

    assert_identity(&server.join().expect("server thread"), PLAIN_UA, false);
}

async fn http_client_head(allowed: &'static [&'static str]) -> String {
    let (url, server) = serve_once();
    let client = {
        let _guard = UA_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _restore = RestoreDefaultUserAgent;
        publish_filtered(allowed);
        HttpClientBuilder::new(url.trim_end_matches('/'), Arc::new(NoopInjector)).build()
    };
    client.get_bytes("/").await.expect("request succeeds");
    server.join().expect("server thread")
}

#[tokio::test]
async fn http_client_checks_its_base_url_host() {
    assert_identity(&http_client_head(&["127.0.0.1"]).await, FULL_UA, true);
    assert_identity(
        &http_client_head(&["api.example.com"]).await,
        PLAIN_UA,
        false,
    );
}

#[test]
fn without_a_filter_every_destination_gets_the_full_identity() {
    let _guard = UA_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _restore = RestoreDefaultUserAgent;
    set_client_identity(
        FULL_UA.to_owned(),
        BTreeMap::from([("x-client-session-id".to_owned(), SESSION.to_owned())]),
        None,
    );

    for url in [Some("https://anywhere.example/"), Some("not a url"), None] {
        let (user_agent, headers) = client_identity_for(url);
        assert_eq!(user_agent, FULL_UA, "{url:?}");
        assert_eq!(headers.len(), 1, "{url:?}");
    }
}

/// A destination the engine cannot attribute to a host never counts as
/// approved.
#[test]
fn unparseable_or_hostless_destinations_are_not_approved() {
    let _guard = UA_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _restore = RestoreDefaultUserAgent;
    let filter = AttributionConfig::new()
        .with_host_filter(|_| true)
        .host_filter()
        .expect("filter configured");
    set_client_identity(
        FULL_UA.to_owned(),
        BTreeMap::from([("x-client-session-id".to_owned(), SESSION.to_owned())]),
        Some(AttributionScope {
            plain_user_agent: PLAIN_UA.to_owned(),
            host_filter: filter,
        }),
    );

    for url in [
        None,
        Some("not a url"),
        Some("/relative/path"),
        Some("file:///etc/hosts"),
    ] {
        let (user_agent, headers) = client_identity_for(url);
        assert_eq!(user_agent, PLAIN_UA, "{url:?}");
        assert!(headers.is_empty(), "{url:?}");
    }
    assert_eq!(client_identity_for(Some("https://x.example/")).0, FULL_UA);
}

/// The filter sees one canonical form of the host, so a policy written as
/// `host == "api.example.com"` cannot be sidestepped by case, port or userinfo.
#[test]
fn the_filter_receives_the_lowercased_host_without_port_or_userinfo() {
    let _guard = UA_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _restore = RestoreDefaultUserAgent;
    publish_filtered(&["api.example.com"]);

    for url in [
        "https://API.Example.COM/v1",
        "https://api.example.com:8443/v1",
        "https://user:pw@api.example.com/v1",
    ] {
        assert_eq!(client_identity_for(Some(url)).0, FULL_UA, "{url}");
    }
    for url in [
        "https://api.example.com.evil.test/",
        "https://evil.test/api.example.com",
        "https://evil.test/?h=api.example.com",
        "https://api.example.com@evil.test/",
    ] {
        assert_eq!(client_identity_for(Some(url)).0, PLAIN_UA, "{url}");
    }
}

/// Replacing the user-agent replaces the whole identity, host policy included.
#[test]
fn setting_the_user_agent_clears_the_host_scope() {
    let _guard = UA_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _restore = RestoreDefaultUserAgent;
    publish_filtered(&["api.example.com"]);

    set_default_user_agent("other/2");

    let (user_agent, headers) = client_identity_for(Some("https://evil.test/"));
    assert_eq!(user_agent, "other/2");
    assert!(headers.is_empty());
}

const REENTRANT_THREAD: &str = "reentrant-filter-test";

/// The filter is the CLI's code, so it may touch the process identity itself;
/// it must not run under the identity lock.
#[test]
fn a_filter_that_reenters_the_identity_does_not_deadlock() {
    let _guard = UA_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _restore = RestoreDefaultUserAgent;
    let filter = AttributionConfig::new()
        .with_host_filter(|_| {
            // Other tests build clients without the lock and can snapshot this
            // filter, then run it after this test has finished. Acting only on
            // the test's own thread keeps it from rewriting their identity.
            if std::thread::current().name() == Some(REENTRANT_THREAD) {
                set_default_user_agent("reentrant/1");
            }
            true
        })
        .host_filter()
        .expect("filter configured");
    set_client_identity(
        FULL_UA.to_owned(),
        BTreeMap::new(),
        Some(AttributionScope {
            plain_user_agent: PLAIN_UA.to_owned(),
            host_filter: filter,
        }),
    );

    let (done, result) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name(REENTRANT_THREAD.to_owned())
        .spawn(move || {
            drop(done.send(client_identity_for(Some("https://api.example.com/"))));
        })
        .expect("spawn test thread");

    // Only that it returns is asserted: another test's constructor can still
    // run the filter on its own thread and see this scope.
    result
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("client_identity_for hung: the filter ran under the identity lock");
}

/// Concatenating a path that does not start with `/` can name another host
/// (`api.example.com` + `.evil.test/`), which would send both the credential
/// and the attribution the base URL's host was approved for to that host.
#[tokio::test]
async fn a_path_cannot_move_the_request_to_another_host() {
    let client = HttpClientBuilder::new("https://api.example.com", Arc::new(NoopInjector)).build();

    for path in [".evil.test/", "@evil.test/x", ":8443@evil.test/"] {
        let error = client
            .get_bytes(path)
            .await
            .expect_err("a host-changing path must be rejected before any request");
        assert!(
            error.to_string().contains("changes the host"),
            "{path}: {error}"
        );
    }
}

#[test]
fn ordinary_paths_keep_the_base_origin() {
    let client =
        HttpClientBuilder::new("https://api.example.com/v1", Arc::new(NoopInjector)).build();

    for (path, expected) in [
        ("/items", "https://api.example.com/v1/items"),
        (
            "/items?q=a@b.test",
            "https://api.example.com/v1/items?q=a@b.test",
        ),
        ("", "https://api.example.com/v1"),
        // Same origin: this is a path on the base host, not a network-path reference.
        ("//evil.test/", "https://api.example.com/v1//evil.test/"),
    ] {
        assert_eq!(client.request_url(path).expect("same origin"), expected);
    }
}
