//! Exclusive scope selection: what a login requests, and how an exclusive
//! session stays narrow across step-up and refresh.

use std::sync::Arc;

use serde_json::json;

use super::bearer_tests::serve_token_json;
use super::scopes::{login_scopes, scopes_to_verify, union_scopes};
use super::tests::valid_token;
use super::{PkceAuthProvider, StoredToken, test_provider};
use crate::auth::{AuthProvider, MemoryStorage};
use crate::middleware::CommandMeta;
use crate::{CredentialRequest, Result, ScopeMode};

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|s| (*s).to_owned()).collect()
}

fn meta_with(scopes: &[&str], mode: ScopeMode) -> CommandMeta {
    let mut meta = CommandMeta::default();
    meta.set_scopes(strings(scopes));
    meta.set_scope_mode(mode);
    meta
}

fn defaults() -> Result<Vec<String>> {
    Ok(strings(&["openid", "default-read"]))
}

#[test]
fn a_normal_login_folds_in_the_defaults() {
    let scopes = login_scopes(false, &[], &strings(&["extra"]), defaults).expect("scopes");
    assert_eq!(scopes, vec!["openid", "default-read", "extra"]);
}

#[test]
fn an_exclusive_login_drops_the_defaults() {
    let scopes = login_scopes(true, &[], &strings(&["extra"]), defaults).expect("scopes");
    assert_eq!(scopes, vec!["extra"]);
}

#[test]
fn an_exclusive_login_does_not_resolve_the_defaults() {
    let resolved = std::cell::Cell::new(false);
    login_scopes(true, &[], &strings(&["extra"]), || {
        resolved.set(true);
        defaults()
    })
    .expect("scopes");
    assert!(!resolved.get(), "defaults must not be resolved");
}

#[test]
fn an_exclusive_login_that_requests_nothing_is_refused() {
    let err = login_scopes(true, &[], &[], defaults)
        .expect_err("an empty scope parameter would fall back to the server's defaults");
    assert!(err.to_string().contains("at least one scope"));
}

#[test]
fn an_exclusive_login_of_only_blank_scopes_is_refused() {
    for blank in [vec![String::new()], strings(&["  ", "\t"])] {
        let err = login_scopes(true, &[], &blank, defaults)
            .expect_err("a blank scope would send an empty scope parameter");
        assert!(err.to_string().contains("at least one scope"), "{blank:?}");
    }
}

/// The step-up case: the session already holds `read`, and a command needs `write`.
#[test]
fn an_exclusive_step_up_requests_only_what_is_granted_and_required() {
    let scopes =
        login_scopes(true, &strings(&["read"]), &strings(&["write"]), defaults).expect("scopes");
    assert_eq!(scopes, vec!["read", "write"]);
}

#[test]
fn a_normal_step_up_still_folds_in_the_defaults() {
    let scopes =
        login_scopes(false, &strings(&["read"]), &strings(&["write"]), defaults).expect("scopes");
    assert_eq!(scopes, vec!["openid", "default-read", "read", "write"]);
}

#[test]
fn switching_back_to_additive_clears_the_exclusive_marker() {
    let mut meta = meta_with(&["a"], ScopeMode::Exclusive);
    assert!(meta.scopes_exclusive());
    meta.set_scope_mode(ScopeMode::Additive);
    assert!(!meta.scopes_exclusive());
}

#[test]
fn always_requested_scopes_are_appended_without_duplicates() {
    let provider = test_provider().with_always_requested_scopes(&["openid", "offline_access"]);
    let requested = union_scopes(
        &strings(&["read", "openid"]),
        &[],
        &provider.always_requested_scopes,
    );
    assert_eq!(requested, vec!["read", "openid", "offline_access"]);
}

#[test]
fn providers_declare_no_always_requested_scopes_by_default() {
    assert!(test_provider().always_requested_scopes.is_empty());
}

/// Always-requested scopes are sent, not required: a token that does not
/// report them as granted still satisfies the command's own requirement.
#[tokio::test]
async fn always_requested_scopes_are_not_checked_against_the_grant() {
    let provider = test_provider().with_always_requested_scopes(&["offline_access"]);
    let mut token = valid_token("opaque-token");
    token.scopes = strings(&["read"]);
    provider.store_cached_token("dev", token).await;
    let meta = meta_with(&["read"], ScopeMode::Additive);
    let req = CredentialRequest::new("dev", "app:list", "read", &meta);

    let credential = provider
        .get_credential_for(&req)
        .await
        .expect("the grant covers the command's scopes");
    assert_eq!(credential.token, "opaque-token");
}

fn expired_with_refresh(exclusive: bool) -> StoredToken {
    let mut token = valid_token("old-access");
    token.expires_at = 0;
    token.refresh_token = Some("refresh-1".to_owned());
    token.scopes = strings(&["read"]);
    token.exclusive_scopes = exclusive;
    token
}

async fn provider_refreshing(stored: &StoredToken) -> PkceAuthProvider {
    let base = serve_token_json(&json!({"access_token": "new-access", "expires_in": 3600}));
    let provider = PkceAuthProvider::new(
        "test",
        "https://example.com/auth",
        format!("{base}token"),
        "client-id",
        &["openid"],
    )
    .with_app_id("app")
    .with_storage(Arc::new(MemoryStorage::default()));
    provider
        .save_stored("dev", stored)
        .await
        .expect("seed stored token");
    provider
}

#[tokio::test]
async fn an_exclusive_session_stays_exclusive_across_a_refresh() {
    let provider = provider_refreshing(&expired_with_refresh(true)).await;

    let refreshed = provider
        .existing_token("dev")
        .await
        .expect("no error")
        .expect("refreshed");

    assert_eq!(refreshed.access_token, "new-access");
    assert!(refreshed.exclusive_scopes);
    let on_disk = provider.load_stored("dev").await.expect("stored");
    assert!(on_disk.exclusive_scopes, "the flag must reach storage too");
}

#[tokio::test]
async fn a_normal_session_stays_normal_across_a_refresh() {
    let provider = provider_refreshing(&expired_with_refresh(false)).await;

    let refreshed = provider
        .existing_token("dev")
        .await
        .expect("no error")
        .expect("refreshed");

    assert!(!refreshed.exclusive_scopes);
}

/// Tokens stored before the field existed must keep the behavior they were
/// issued under.
#[test]
fn a_token_stored_before_the_flag_existed_is_not_exclusive() {
    let legacy = json!({
        "access_token": "a",
        "expires_at": 4_102_444_800_i64,
        "refresh_token": null,
        "scopes": ["read"],
    });
    let token: StoredToken = serde_json::from_value(legacy).expect("legacy token decodes");
    assert!(!token.exclusive_scopes);
}

#[test]
fn the_flag_round_trips_through_storage() {
    let mut token = valid_token("a");
    token.exclusive_scopes = true;
    let json = serde_json::to_string(&token).expect("serialize");
    let back: StoredToken = serde_json::from_str(&json).expect("deserialize");
    assert!(back.exclusive_scopes);
}

#[test]
fn always_requested_scopes_are_never_verified_even_when_named() {
    let verify = scopes_to_verify(
        &strings(&["read", "openid"]),
        &strings(&["openid", "offline_access"]),
    );
    assert_eq!(verify, vec!["read"]);
}

/// `--only-scopes openid read` on a provider that always requests `openid`: a
/// server that reports only `read` must not fail the login over `openid`.
#[tokio::test]
async fn naming_an_always_requested_scope_does_not_require_it_to_be_granted() {
    let provider = test_provider().with_always_requested_scopes(&["openid"]);
    let mut token = valid_token("opaque-token");
    token.scopes = strings(&["read"]);
    provider.store_cached_token("dev", token).await;
    let meta = meta_with(&["read", "openid"], ScopeMode::Additive);
    let req = CredentialRequest::new("dev", "app:list", "read", &meta);

    let credential = provider
        .get_credential_for(&req)
        .await
        .expect("openid is requested, not verified, so the grant covers the command");
    assert_eq!(credential.token, "opaque-token");
}

fn explicit_login(scopes: &[&str], mode: ScopeMode) -> CommandMeta {
    let mut meta = meta_with(scopes, mode);
    meta.set_explicit_login();
    meta
}

/// A stored token that survived the best-effort logout must not stand in for an
/// explicit login. With a requirement the token already covers, reuse would
/// return it; the login must instead start a flow, which is observable here as
/// the blank-scope refusal that precedes any browser.
#[tokio::test]
async fn an_explicit_exclusive_login_ignores_a_surviving_stored_token() {
    let provider = test_provider();
    let mut token = valid_token("wide-token");
    token.scopes = strings(&["read", "write"]);
    provider.store_cached_token("dev", token).await;

    let ordinary = meta_with(&[], ScopeMode::Additive);
    provider
        .get_credential_for(&CredentialRequest::new(
            "dev", "app:list", "read", &ordinary,
        ))
        .await
        .expect("an ordinary command still reuses the cached token");

    let exclusive = explicit_login(&[" "], ScopeMode::Exclusive);
    let err = provider
        .get_credential_for(&CredentialRequest::new("dev", "", "", &exclusive))
        .await
        .expect_err("the cached wide token must not satisfy an exclusive login");
    assert!(err.to_string().contains("at least one scope"));
}

/// An additive login after an exclusive session must not inherit its marker: if
/// the old token survived logout, reusing it would keep later step-ups narrow
/// and skip the defaults the user just asked for.
///
/// The callback port is occupied so a login that does start a flow fails at the
/// bind, before any browser opens or any network call is made; reaching that
/// error is what proves the surviving token was bypassed.
#[tokio::test]
async fn an_explicit_additive_login_ignores_a_surviving_exclusive_token() {
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a port to occupy");
    let port = occupied.local_addr().expect("local addr").port();
    let provider = test_provider().with_redirect_port(port);
    let mut token = valid_token("narrow-token");
    token.scopes = strings(&["read"]);
    token.exclusive_scopes = true;
    provider.store_cached_token("dev", token).await;

    let ordinary = meta_with(&[], ScopeMode::Additive);
    let credential = provider
        .get_credential_for(&CredentialRequest::new(
            "dev", "app:list", "read", &ordinary,
        ))
        .await
        .expect("an ordinary command reuses the cached token");
    assert_eq!(credential.token, "narrow-token");

    let additive = explicit_login(&[], ScopeMode::Additive);
    let err = provider
        .get_credential_for(&CredentialRequest::new("dev", "", "", &additive))
        .await
        .expect_err("an explicit login must start a flow, not reuse the stored token");
    assert!(
        err.to_string().contains("failed to bind callback server"),
        "{err}"
    );
}

#[test]
fn explicit_login_is_off_unless_marked() {
    let mut meta = CommandMeta::default();
    assert!(!meta.is_explicit_login());
    meta.set_explicit_login();
    assert!(meta.is_explicit_login());
}
