//! The interactive browser login (authorization request, loopback callback, code
//! exchange) and the two token-endpoint calls

use super::{
    PkceAuthProvider, StoredToken,
    callback_server::{
        CallbackTimeouts, emit_browser_login_prompt, pkce_challenge, random_nonce, random_state,
        wait_for_callback,
    },
    issuer::IssuerCheck,
    oauth_config::OAuthSection,
    scopes::verify_id_token_nonce,
    token_endpoint,
};
use crate::{Result, error::CliCoreError};

/// Runs the browser PKCE flow requesting exactly `scopes` (used both for the
/// default login and for scope step-up, which requests a wider union).
pub(super) async fn run_pkce_flow_with(
    provider: &PkceAuthProvider,
    oauth: &OAuthSection,
    scopes: &[String],
) -> Result<StoredToken> {
    let (code_verifier, code_challenge) = pkce_challenge();
    let state = random_state();
    let nonce = random_nonce();
    let scope = scopes.join(" ");
    let (listener, redirect_uri, callback_path) = provider.bind_callback_listener()?;

    let auth_params = [
        ("response_type", "code"),
        ("client_id", &oauth.client_id),
        ("redirect_uri", &redirect_uri),
        ("scope", &scope),
        ("state", &state),
        ("nonce", &nonce),
        ("code_challenge", &code_challenge),
        ("code_challenge_method", "S256"),
    ];
    let url = url::Url::parse_with_params(&oauth.auth_url, &auth_params)
        .map_err(|err| CliCoreError::message(format!("invalid auth URL: {err}")))?;

    emit_browser_login_prompt(&url);
    if let Err(err) = open::that(url.as_str()) {
        tracing::debug!(error = %err, "failed to auto-open the browser for authentication");
    }

    let issuer = issuer_check(provider, oauth);
    let code = wait_for_callback(
        listener,
        &state,
        &callback_path,
        issuer.as_ref(),
        CallbackTimeouts::DEFAULT,
    )
    .await?;
    let token = exchange_code_for_token(
        provider,
        oauth,
        &code,
        &code_verifier,
        &redirect_uri,
        scopes,
    )
    .await?;
    verify_id_token_nonce(&token, &nonce, provider.require_nonce)?;
    Ok(token)
}

/// What a login response's `iss` must be, if anything.
///
/// An issuer given to [`PkceAuthProvider::with_expected_issuer`] is
/// always required. Otherwise the discovered issuer applies, but only when this
/// login's authorization endpoint is the discovered one: an environment that
/// overrides it points at a different server, whose `iss` is not the
/// discovery's. Discovery has been fetched by then if it supplied the endpoint,
/// so this never touches the network.
pub(super) fn issuer_check(
    provider: &PkceAuthProvider,
    oauth: &OAuthSection,
) -> Option<IssuerCheck> {
    if let Some(issuer) = &provider.expected_issuer {
        return Some(IssuerCheck::required(issuer));
    }
    let discovery = provider.discovery.as_ref()?;
    let endpoints = discovery
        .fetched()
        .filter(|endpoints| endpoints.authorization_endpoint() == oauth.auth_url)?;
    Some(if endpoints.iss_parameter_supported() {
        IssuerCheck::required(discovery.issuer())
    } else {
        IssuerCheck::if_present(discovery.issuer())
    })
}

/// Builds a POST to an OAuth token endpoint on the provider's shared client.
///
/// Token traffic does not go through [`HttpClient`](crate::transport::HttpClient)
/// — that client is built for authenticated, JSON-bodied backend calls,
/// whereas the token endpoint is unauthenticated and form-encoded. The
/// user-agent and timeout are attached here per request (read at call time)
/// so every outbound call, including credential acquisition and refresh, is
/// attributed consistently and bounded.
pub(super) fn token_request(
    provider: &PkceAuthProvider,
    token_url: &str,
    params: &[(&str, &str)],
) -> reqwest::RequestBuilder {
    provider
        .client
        .post(token_url)
        .header(
            reqwest::header::USER_AGENT,
            crate::transport::client::user_agent_for(token_url),
        )
        .timeout(provider.token_timeout)
        .form(params)
}

pub(super) async fn exchange_code_for_token(
    provider: &PkceAuthProvider,
    oauth: &OAuthSection,
    code: &str,
    code_verifier: &str,
    redirect_uri: &str,
    requested_scopes: &[String],
) -> Result<StoredToken> {
    let params = [
        ("grant_type", "authorization_code"),
        ("client_id", &oauth.client_id),
        ("redirect_uri", redirect_uri),
        ("code", code),
        ("code_verifier", code_verifier),
    ];
    let request = token_request(provider, &oauth.token_url, &params);
    token_endpoint::fetch_tokens(request, token_endpoint::EXCHANGE, requested_scopes).await
}

pub(super) async fn refresh_access_token(
    provider: &PkceAuthProvider,
    oauth: &OAuthSection,
    refresh_token: &str,
    prior_scopes: &[String],
) -> Result<StoredToken> {
    let params = [
        ("grant_type", "refresh_token"),
        ("client_id", &oauth.client_id),
        ("refresh_token", refresh_token),
    ];
    let request = token_request(provider, &oauth.token_url, &params);
    token_endpoint::fetch_tokens(request, token_endpoint::REFRESH, prior_scopes).await
}
