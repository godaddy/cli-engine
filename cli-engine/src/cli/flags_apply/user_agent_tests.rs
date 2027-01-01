use std::collections::BTreeMap;

use super::*;
use crate::cli::{BuildInfo, Cli, CliConfig};
use crate::transport::Signals;

#[test]
fn user_agent_string_derives_name_and_version_by_default() {
    let config = CliConfig::new("gdx", "GoDaddy CLI", "gdx").with_build(BuildInfo::new("1.2.3"));
    assert_eq!(config.user_agent_string(), "gdx/1.2.3");
}

#[test]
fn user_agent_string_prefers_explicit_override() {
    let config = CliConfig::new("gdx", "GoDaddy CLI", "gdx")
        .with_build(BuildInfo::new("1.2.3"))
        .with_user_agent("gdx-cli/9.9 (custom)");
    assert_eq!(config.user_agent_string(), "gdx-cli/9.9 (custom)");
}

#[test]
fn user_agent_string_omits_version_when_absent() {
    let config = CliConfig::new("gdx", "GoDaddy CLI", "gdx");
    assert_eq!(config.user_agent_string(), "gdx");
}

#[test]
fn install_client_identity_publishes_config_value() {
    let _guard = crate::transport::client::UA_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _restore = crate::transport::client::RestoreDefaultUserAgent;
    crate::transport::set_default_user_agent("cli/dev");
    let cli =
        Cli::new(CliConfig::new("uatest", "UA test", "uatest").with_build(BuildInfo::new("4.5.6")));
    cli.install_client_identity();
    assert_eq!(
        crate::transport::client::default_user_agent(),
        "uatest/4.5.6"
    );
}

fn harness_signals(app_id: &str) -> Signals {
    Signals::from_lookup(
        app_id,
        |name| match name {
            "CLAUDECODE" => Some("1".to_owned()),
            "CLAUDE_CODE_SESSION_ID" => Some("session-abc".to_owned()),
            _ => None,
        },
        |_| false,
        false,
    )
}

/// A CLI that never opted in must not run harness detection at all (no env
/// reads, no filesystem probes), yet must still publish its base user-agent
/// and drop any headers a previous run left behind.
#[test]
fn disabled_attribution_skips_detection_and_clears_old_headers() {
    let _guard = crate::transport::client::UA_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _restore = crate::transport::client::RestoreDefaultUserAgent;
    crate::transport::client::set_client_identity(
        "previous/1".to_owned(),
        BTreeMap::from([("x-client-session-id".to_owned(), "stale".to_owned())]),
        None,
    );
    let cli =
        Cli::new(CliConfig::new("plain", "Plain", "plain").with_build(BuildInfo::new("3.0.0")));

    let mut collected = 0;

    cli.publish_client_identity(|| {
        collected += 1;
        harness_signals("plain")
    });

    assert_eq!(collected, 0, "detection must not run when disabled");
    let (user_agent, headers) = crate::transport::client::client_identity_for(None);
    assert_eq!(user_agent, "plain/3.0.0");
    assert!(headers.is_empty(), "stale headers survived: {headers:?}");
}

#[test]
fn enabled_attribution_collects_signals_exactly_once() {
    let _guard = crate::transport::client::UA_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _restore = crate::transport::client::RestoreDefaultUserAgent;
    let cli = Cli::new(
        CliConfig::new("attr", "Attr", "attr")
            .with_build(BuildInfo::new("1.0.0"))
            .with_client_attribution(crate::transport::AttributionConfig::new()),
    );
    let mut collected = 0;

    cli.publish_client_identity(|| {
        collected += 1;
        harness_signals("attr")
    });

    assert_eq!(collected, 1);
    let (user_agent, headers) = crate::transport::client::client_identity_for(None);
    assert_eq!(user_agent, "attr/1.0.0 mode/agent agent/claude-code");
    assert!(headers.contains_key("x-client-session-id"));
}

/// The CLI's host filter is published with the identity, so the transport
/// layer applies it without any per-client wiring.
#[test]
fn published_host_filter_limits_attribution_to_approved_hosts() {
    let _guard = crate::transport::client::UA_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _restore = crate::transport::client::RestoreDefaultUserAgent;
    let cli = Cli::new(
        CliConfig::new("attr", "Attr", "attr")
            .with_build(BuildInfo::new("1.0.0"))
            .with_client_attribution(
                crate::transport::AttributionConfig::new()
                    .with_host_filter(|host| host.ends_with(".example.com")),
            ),
    );

    cli.publish_client_identity(|| harness_signals("attr"));

    let (approved_ua, approved_headers) =
        crate::transport::client::client_identity_for(Some("https://api.example.com/v1"));
    assert_eq!(approved_ua, "attr/1.0.0 mode/agent agent/claude-code");
    assert!(approved_headers.contains_key("x-client-session-id"));
    let (other_ua, other_headers) =
        crate::transport::client::client_identity_for(Some("https://bucket.s3.amazonaws.com/"));
    assert_eq!(other_ua, "attr/1.0.0");
    assert!(other_headers.is_empty());
}

/// A CLI that does not publish a filter keeps today's behavior: attribution
/// goes everywhere, and a stale filter from a previous run does not linger.
#[test]
fn republishing_without_a_filter_drops_the_previous_filter() {
    let _guard = crate::transport::client::UA_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _restore = crate::transport::client::RestoreDefaultUserAgent;
    let filtered = Cli::new(
        CliConfig::new("attr", "Attr", "attr").with_client_attribution(
            crate::transport::AttributionConfig::new().with_host_filter(|_| false),
        ),
    );
    filtered.publish_client_identity(|| harness_signals("attr"));
    let unfiltered = Cli::new(
        CliConfig::new("attr", "Attr", "attr")
            .with_client_attribution(crate::transport::AttributionConfig::new()),
    );

    unfiltered.publish_client_identity(|| harness_signals("attr"));

    let (user_agent, headers) =
        crate::transport::client::client_identity_for(Some("https://anywhere.test/"));
    assert!(user_agent.contains("agent/claude-code"), "{user_agent}");
    assert!(headers.contains_key("x-client-session-id"));
}

#[test]
fn client_identity_without_attribution_is_the_plain_user_agent() {
    let cli =
        Cli::new(CliConfig::new("attr", "Attr test", "attr").with_build(BuildInfo::new("1.0.0")));

    let (user_agent, headers) = cli.client_identity(&harness_signals("attr"));

    assert_eq!(user_agent, "attr/1.0.0");
    assert!(headers.is_empty());
}

#[test]
fn client_identity_with_attribution_extends_the_base_user_agent() {
    let cli = Cli::new(
        CliConfig::new("attr", "Attr test", "attr")
            .with_build(BuildInfo::new("1.0.0"))
            .with_client_attribution(crate::transport::AttributionConfig::new()),
    );

    let (user_agent, headers) = cli.client_identity(&harness_signals("attr"));

    assert_eq!(user_agent, "attr/1.0.0 mode/agent agent/claude-code");
    assert_eq!(headers.len(), 1);
    assert!(headers.contains_key("x-client-session-id"));
}

#[test]
fn client_identity_extends_an_explicit_user_agent_override() {
    let cli = Cli::new(
        CliConfig::new("attr", "Attr test", "attr")
            .with_user_agent("custom/9")
            .with_client_attribution(crate::transport::AttributionConfig::new()),
    );

    let (user_agent, _) = cli.client_identity(&harness_signals("attr"));

    assert!(user_agent.starts_with("custom/9 mode/agent"));
}

#[test]
fn install_debug_transport_logger_tracks_the_debug_pattern() {
    // Asserts on `debug_transport_logger_for`'s decision directly rather
    // than publishing to and reading back the process-wide default
    // logger, which `Cli::run` republishes on every call — including the
    // many unrelated tests that call `cli.run(...)` with no `--debug`
    // flag and would otherwise race with this assertion.

    // `transport` selected -> an active (enabled) logger is built.
    assert!(debug_transport_logger_for("transport", &[]).enabled());

    // Wildcard with transport excluded -> a disabled (noop) logger.
    assert!(!debug_transport_logger_for("*,-transport", &[]).enabled());

    // Empty pattern -> disabled (noop).
    assert!(!debug_transport_logger_for("", &[]).enabled());
}
