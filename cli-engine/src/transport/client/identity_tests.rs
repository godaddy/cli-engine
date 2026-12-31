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
