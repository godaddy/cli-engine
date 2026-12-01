//! Which environments have a stored credential, for `auth status`.
//!
//! The storage backends cannot enumerate: the system keychain has no list-by-prefix,
//! and a scan of the credentials directory is ambiguous, since `<provider>-<env>.json`
//! reads the same for provider `a` with env `b-c` as for provider `a-b` with env `c`.
//! So the provider asks about the environments it knows: the ones it was declared
//! with (`with_environments`) and any it holds a token for in memory, and keeps those
//! the backend really has a credential for.

use std::collections::BTreeSet;

use super::PkceAuthProvider;

/// Every known environment that has a stored credential, sorted.
///
/// A credential saved under a name that is neither declared nor cached in this
/// process is not found: there is nothing to ask the backend about. Declare the
/// environments with `with_environments`.
///
/// Reading the declared environments reads `environments.toml`, which is blocking
/// file I/O, and each one costs a load from the backend.
pub(super) async fn environments_with_credentials(provider: &PkceAuthProvider) -> Vec<String> {
    let mut candidates: BTreeSet<String> = provider
        .environments
        .as_ref()
        .map(|environments| environments.list().into_iter().collect())
        .unwrap_or_default();
    candidates.extend(provider.cache.read().await.keys().cloned());

    let mut present = Vec::new();
    for env in candidates {
        if provider.has_stored(&env).await {
            present.push(env);
        }
    }
    present
}
