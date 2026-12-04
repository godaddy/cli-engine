use clap::{Arg, ArgAction};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Dispatcher, ScopeMode};
use crate::{
    CliCoreError, CommandContext, CommandResult, CommandSpec, Credential, GroupSpec, HumanViewDef,
    Result, RuntimeCommandSpec, RuntimeGroupSpec, TableColumn, Tier,
};

/// Human view id the built-in `auth status` command renders with.
///
/// Register a [`HumanViewDef`] under this id (via
/// [`CliConfig::with_view`](crate::CliConfig::with_view) or
/// [`register_global_human_view`](crate::register_global_human_view)) to
/// replace the engine's [`default_auth_status_view`].
pub const AUTH_STATUS_VIEW_ID: &str = "auth:status";

/// Human view id the built-in `auth login` command renders with. See
/// [`AUTH_STATUS_VIEW_ID`].
pub const AUTH_LOGIN_VIEW_ID: &str = "auth:login";

/// The engine's default human view for `auth status`: identity and expiry
/// first, then the environment and provider they belong to.
///
/// A consumer overriding [`AUTH_STATUS_VIEW_ID`] can start from this and
/// drop or reorder columns, for example to hide `provider` when only one is
/// registered.
#[must_use]
pub fn default_auth_status_view() -> HumanViewDef {
    HumanViewDef::new(
        AUTH_STATUS_VIEW_ID,
        vec![
            TableColumn::new("identity", "Identity"),
            TableColumn::new("expires_at", "Expires"),
            TableColumn::new("env", "Env"),
            TableColumn::new("provider", "Provider"),
            TableColumn::new("expired", "Expired"),
            TableColumn::new("refreshable", "Refreshable"),
            TableColumn::new("scopes", "Scopes"),
        ],
    )
}

/// The engine's default human view for `auth login`. See
/// [`default_auth_status_view`].
#[must_use]
pub fn default_auth_login_view() -> HumanViewDef {
    HumanViewDef::new(
        AUTH_LOGIN_VIEW_ID,
        vec![
            TableColumn::new("identity", "Identity"),
            TableColumn::new("expires_at", "Expires"),
            TableColumn::new("env", "Env"),
            TableColumn::new("provider", "Provider"),
            TableColumn::new("refreshable", "Refreshable"),
            TableColumn::new("scopes", "Scopes"),
        ],
    )
}

/// Data rendered after a successful `auth login`.
///
/// Built by [`login_and_build`]/[`login_and_build_with_scopes`] from the
/// dispatcher's [`Credential`]. Consumer code receives it as a command
/// result and should not construct it directly — `#[non_exhaustive]` lets
/// this framework add fields (as it did for [`refreshable`](Self::refreshable))
/// without another breaking release.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[non_exhaustive]
pub struct AuthLoginResult {
    /// Provider used for login.
    pub provider: String,
    /// Environment used for login.
    pub env: String,
    /// Authenticated identity.
    pub identity: String,
    /// Credential expiration timestamp.
    pub expires_at: String,
    /// OAuth scopes granted to the new credential, empty when the provider
    /// doesn't expose scope data (e.g. PATs). Mirrors
    /// [`AuthStatusEntry::scopes`], so `auth login`'s output is consistent
    /// with a subsequent `auth status`.
    #[serde(default)]
    pub scopes: Vec<String>,
    /// Whether a renewal mechanism was issued for the new credential (e.g.
    /// an OAuth refresh token) — reflects presence, not verified validity.
    /// Mirrors [`AuthStatusEntry::refreshable`].
    #[serde(default)]
    pub refreshable: bool,
}

/// Data rendered by `auth status`.
///
/// Built by [`status_result`]/[`to_status_entry`] from the dispatcher's
/// [`Credential`] (or its absence). Consumer code receives it as a command
/// result and should not construct it directly — `#[non_exhaustive]` lets
/// this framework add fields (as it did for [`refreshable`](Self::refreshable))
/// without another breaking release.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[non_exhaustive]
pub struct AuthStatusEntry {
    /// Provider name.
    pub provider: String,
    /// Environment name.
    pub env: String,
    /// Cached identity, empty when missing or unavailable.
    pub identity: String,
    /// Credential expiration timestamp, empty when missing or unavailable.
    pub expires_at: String,
    /// OAuth scopes granted to the cached credential, empty when missing,
    /// unavailable, or the provider doesn't expose scope data (e.g. PATs).
    #[serde(default)]
    pub scopes: Vec<String>,
    /// Whether the cached credential is expired or unavailable.
    pub expired: bool,
    /// Whether a renewal mechanism (e.g. an OAuth refresh token) is on file
    /// for this credential — reflects presence, not verified validity, since
    /// that's only discoverable by attempting a renewal. Always `false` when
    /// there is no cached credential, or the provider has no such mechanism
    /// (e.g. PATs) — `expired && !refreshable` means the next command
    /// definitely needs `auth login`, while `expired && refreshable` means it
    /// will attempt a silent renewal first and only fall back to an
    /// interactive login if that fails.
    #[serde(default)]
    pub refreshable: bool,
}

/// Builds the built-in runtime `auth` command group.
#[must_use]
pub fn auth_command_group(default_provider: &str, registered_names: &[String]) -> RuntimeGroupSpec {
    let effective_default = effective_default_provider(default_provider, registered_names);
    RuntimeGroupSpec::new(GroupSpec::new("auth", "Manage authentication credentials"))
        .with_command(RuntimeCommandSpec::new_with_context(
            CommandSpec::new("login", "Authenticate and cache credentials")
                .with_system("auth")
                .with_tier(Tier::Mutate)
                .mutates(true)
                .no_auth(true)
                .with_view_id(AUTH_LOGIN_VIEW_ID)
                .with_json_schema::<AuthLoginResult>()
                .with_arg(provider_arg(&effective_default, registered_names))
                .with_arg(Arg::new("env").long("env").value_name("ENV"))
                .with_arg(
                    Arg::new("scope")
                        .long("scope")
                        .short('s')
                        .value_name("SCOPE")
                        // One scope per occurrence, repeatable: `--scope a --scope b`.
                        // `ArgAction::Append` requires a value, so a bare `--scope`
                        // is rejected rather than silently doing nothing.
                        .action(ArgAction::Append)
                        .help(
                            "Additional OAuth scope to request (repeatable; also accepts \
                             comma- or space-separated lists)",
                        )
                        .conflicts_with("only-scopes"),
                )
                .with_arg(
                    Arg::new("only-scopes")
                        .long("only-scopes")
                        .value_name("SCOPE")
                        // Same shape as `--scope`; `--only-scopes a --only-scopes b`.
                        .action(ArgAction::Append)
                        .help(
                            "Request these OAuth scopes instead of the \
                            provider's defaults (repeatable; also accepts comma- or \
                            space-separated lists). The provider may still add scopes \
                            it always requires",
                        ),
                ),
            async |context| {
                let provider = string_arg(&context.args, "provider");
                let env = env_arg(&context)?;
                let (scopes, mode) = login_scopes(&context.args)?;
                serde_json::to_value(
                    login_and_build_with_scope_mode(
                        &context.middleware.auth,
                        &provider,
                        &env,
                        &scopes,
                        mode,
                    )
                    .await?,
                )
                .map(CommandResult::new)
                .map_err(Into::into)
            },
        ))
        .with_command(RuntimeCommandSpec::new_with_context(
            CommandSpec::new("status", "Show cached credential status")
                .with_system("auth")
                .no_auth(true)
                .with_view_id(AUTH_STATUS_VIEW_ID)
                .with_json_schema::<AuthStatusEntry>()
                .with_arg(provider_arg(&effective_default, registered_names))
                .with_arg(Arg::new("env").long("env").value_name("ENV")),
            async |context| {
                let provider = string_arg(&context.args, "provider");
                let env = string_arg(&context.args, "env");
                status_result(&context.middleware.auth, &provider, &env)
                    .await
                    .map(CommandResult::new)
            },
        ))
        .with_command(RuntimeCommandSpec::new_with_context(
            CommandSpec::new("logout", "Clear cached credentials")
                .with_system("auth")
                .with_tier(Tier::Mutate)
                .mutates(true)
                .no_auth(true)
                .with_arg(provider_arg(&effective_default, registered_names))
                .with_arg(Arg::new("env").long("env").value_name("ENV")),
            async |context| {
                let provider = string_arg(&context.args, "provider");
                let env = env_arg(&context)?;
                logout_result(&context.middleware.auth, &provider, &env)
                    .await
                    .map(CommandResult::new)
            },
        ))
}

fn effective_default_provider(default_provider: &str, registered_names: &[String]) -> String {
    if default_provider.is_empty() {
        registered_names.first().cloned().unwrap_or_default()
    } else {
        default_provider.to_owned()
    }
}

fn string_arg(args: &serde_json::Map<String, Value>, name: &str) -> String {
    args.get(name)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn env_arg(context: &CommandContext) -> Result<String> {
    if let Some(env) = context.user_args.get("env").and_then(Value::as_str) {
        if env.is_empty() {
            return Err(missing_env_error());
        }
        return Ok(env.to_owned());
    }

    if !context.middleware.env.is_empty() {
        return Ok(context.middleware.env.clone());
    }

    Err(missing_env_error())
}

fn missing_env_error() -> CliCoreError {
    CliCoreError::message(
        "auth: missing environment; pass --env or configure a default environment",
    )
}

/// Reads `auth login`'s scope flags: `--only-scopes` selects
/// [`ScopeMode::Exclusive`], otherwise `--scope` values are additive.
///
/// # Errors
///
/// `--only-scopes` was given without any non-empty value. Authorizing nothing
/// is never intended, and silently falling back to the defaults would grant
/// more than was asked for.
fn login_scopes(args: &serde_json::Map<String, Value>) -> Result<(Vec<String>, ScopeMode)> {
    if args.contains_key("only-scopes") {
        let scopes = string_vec_arg(args, "only-scopes");
        if scopes.is_empty() {
            return Err(CliCoreError::message(
                "--only-scopes needs at least one non-empty scope",
            ));
        }
        return Ok((scopes, ScopeMode::Exclusive));
    }
    Ok((string_vec_arg(args, "scope"), ScopeMode::Additive))
}

/// Reads a repeatable scope argument as a `Vec<String>`, accepting either a
/// JSON array (one entry per occurrence) or a single string.
///
/// Each occurrence may hold several scopes separated by commas or whitespace,
/// so `--scope a,b`, `--scope "a b"` and `--scope a --scope b` all mean the
/// same. Splitting also trims, and empty or blank occurrences yield nothing: a
/// padded or space-joined value kept whole would be sent as one scope and then
/// fail the post-login check against what the server reports as granted.
fn string_vec_arg(args: &serde_json::Map<String, Value>, name: &str) -> Vec<String> {
    let occurrences: Vec<&str> = match args.get(name) {
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).collect(),
        Some(Value::String(value)) => vec![value.as_str()],
        _ => Vec::new(),
    };
    occurrences
        .into_iter()
        .flat_map(|value| value.split(|c: char| c == ',' || c.is_whitespace()))
        .filter(|scope| !scope.is_empty())
        .map(str::to_owned)
        .collect()
}

fn provider_arg(default_provider: &str, registered_names: &[String]) -> Arg {
    let names = registered_names.join(", ");
    let help = format!("Auth provider name (one of: [{names}])");
    let mut arg = Arg::new("provider")
        .long("provider")
        .value_name("NAME")
        .help(help);
    if !default_provider.is_empty() {
        arg = arg.default_value(default_provider.to_owned());
    }
    arg
}

/// Runs dispatcher login and converts the credential to renderable output.
pub async fn login_and_build(
    dispatcher: &Dispatcher,
    provider: &str,
    env: &str,
) -> Result<AuthLoginResult> {
    login_and_build_with_scopes(dispatcher, provider, env, &[]).await
}

/// Like [`login_and_build`], but requests `additional_scopes` on top of the
/// provider's defaults (used by `auth login --scope`).
pub async fn login_and_build_with_scopes(
    dispatcher: &Dispatcher,
    provider: &str,
    env: &str,
    additional_scopes: &[String],
) -> Result<AuthLoginResult> {
    login_and_build_with_scope_mode(
        dispatcher,
        provider,
        env,
        additional_scopes,
        ScopeMode::Additive,
    )
    .await
}

/// Like [`login_and_build_with_scopes`], with an explicit [`ScopeMode`]
/// (used by `auth login --only-scopes`).
pub async fn login_and_build_with_scope_mode(
    dispatcher: &Dispatcher,
    provider: &str,
    env: &str,
    scopes: &[String],
    mode: ScopeMode,
) -> Result<AuthLoginResult> {
    let credential = dispatcher
        .login_with_scope_mode(provider, env, scopes, mode)
        .await?;
    Ok(AuthLoginResult {
        provider: provider.to_owned(),
        env: env.to_owned(),
        identity: credential.identity,
        expires_at: credential.expires_at,
        scopes: credential.scopes,
        refreshable: credential.refreshable,
    })
}

/// Builds the JSON value rendered by `auth status`.
pub async fn status_result(dispatcher: &Dispatcher, provider: &str, env: &str) -> Result<Value> {
    if !provider.is_empty() && !env.is_empty() {
        let credential = dispatcher.status(provider, env).await?;
        return serde_json::to_value(to_status_entry(provider, env, Some(&credential)))
            .map_err(Into::into);
    }

    let out = dispatcher
        .all_statuses()
        .await
        .iter()
        .map(|entry| {
            if entry.error.is_some() {
                AuthStatusEntry {
                    provider: entry.provider.clone(),
                    env: entry.env.clone(),
                    identity: String::new(),
                    expires_at: String::new(),
                    scopes: Vec::new(),
                    expired: true,
                    refreshable: false,
                }
            } else {
                to_status_entry(&entry.provider, &entry.env, entry.credential.as_ref())
            }
        })
        .collect::<Vec<_>>();
    serde_json::to_value(out).map_err(Into::into)
}

/// Runs dispatcher logout and builds the renderable result.
pub async fn logout_result(dispatcher: &Dispatcher, provider: &str, env: &str) -> Result<Value> {
    dispatcher.logout(provider, env).await?;
    Ok(json!({
        "provider": provider,
        "env": env,
        "status": "logged out",
    }))
}

/// Converts an optional credential into an auth status row.
#[must_use]
pub fn to_status_entry(
    provider: &str,
    env: &str,
    credential: Option<&Credential>,
) -> AuthStatusEntry {
    credential.map_or_else(
        || AuthStatusEntry {
            provider: provider.to_owned(),
            env: env.to_owned(),
            identity: String::new(),
            expires_at: String::new(),
            scopes: Vec::new(),
            expired: true,
            refreshable: false,
        },
        |credential| AuthStatusEntry {
            provider: provider.to_owned(),
            env: env.to_owned(),
            identity: credential.identity.clone(),
            expires_at: credential.expires_at.clone(),
            scopes: credential.scopes.clone(),
            expired: credential.is_expired(),
            refreshable: credential.refreshable,
        },
    )
}
