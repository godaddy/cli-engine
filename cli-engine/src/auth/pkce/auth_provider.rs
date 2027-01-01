//! [`PkceAuthProvider`]'s implementation of the engine's [`AuthProvider`] trait:
//! how a credential is resolved for a command, reported by `auth status`, and cleared.
//!
//! A trait impl rather than methods, so it can live apart from the provider's
//! inherent impl, which the lint against multiple inherent impls keeps in one place.

use async_trait::async_trait;

use super::{
    PkceAuthProvider, StepUp, Verification, credential_build::rfc3339_secs, ensure_granted,
    enumerate, granted_scopes, login_scopes, plan_step_up, scopes_to_verify,
};
use crate::{Credential, Result, auth::AuthProvider, auth::CredentialRequest, error::CliCoreError};

#[async_trait]
impl AuthProvider for PkceAuthProvider {
    fn name(&self) -> &str {
        &self.name
    }

    async fn get_credential(&self, env: &str, _command: &str, _tier: &str) -> Result<Credential> {
        let token = self.resolve_token(env).await?;
        self.bearer_credential(env, &token)
    }

    async fn get_credential_for(&self, req: &CredentialRequest<'_>) -> Result<Credential> {
        let env = req.env;
        let required = &req.meta.scopes;
        // Always-requested scopes are sent but never checked against the grant,
        // even when also named in `required`.
        let verify = scopes_to_verify(required, &self.always_requested_scopes);
        let exclusive_login = req.meta.scopes_exclusive();
        let explicit_login = req.meta.is_explicit_login();

        // Look for a usable token WITHOUT launching a flow, so we can pick the
        // scope set for a single login rather than authenticating twice (e.g.
        // `auth login --scope X` logs out first; resolving defaults and then
        // stepping up would open the browser twice). An explicit login never
        // reuses one: logout is best-effort, so a token that survived it could
        // carry a different grant, or a different exclusive marker, than the
        // login asked for.
        let existing = if explicit_login {
            None
        } else {
            self.existing_token(env).await?
        };
        if let Some(token) = existing {
            // Decide based on what the token grants (JWT claim plus the scopes it
            // was obtained with).
            let granted = granted_scopes(&token);
            match plan_step_up(&granted, &verify, &self.scope_hierarchy) {
                StepUp::Covered => return self.bearer_credential(env, &token),
                // Step-up is re-consent: the authorization server has no silent
                // scope-expansion grant, so acquire the missing scopes with a
                // fresh login — the same browser flow the no-token path runs
                // below, rather than failing when stdio is not a TTY. Resolve
                // per-env defaults only now (off the cached-token hot path) and
                // request defaults ∪ already-granted ∪ required so step-up never
                // drops previously-acquired scopes. A session that began
                // exclusive stays narrow: no defaults, just granted ∪ required.
                StepUp::Reauthenticate => {
                    let exclusive = token.exclusive_scopes;
                    let union =
                        login_scopes(exclusive, &granted, required, || self.effective_scopes(env))?;
                    let token = self.reauthenticate(env, &union, exclusive).await?;
                    ensure_granted(env, &token, &verify, &self.scope_hierarchy)?;
                    return self.bearer_credential(env, &token);
                }
            }
        }

        // No usable token: authenticate once, requesting defaults ∪ required.
        let union = login_scopes(exclusive_login, &[], required, || {
            self.effective_scopes(env)
        })?;
        let token = self.reauthenticate(env, &union, exclusive_login).await?;
        ensure_granted(env, &token, &verify, &self.scope_hierarchy)?;
        self.bearer_credential(env, &token)
    }

    async fn status(&self, env: &str) -> Result<Credential> {
        let Some(mut token) = self.load_stored(env).await else {
            return Err(CliCoreError::message(format!(
                "not logged in for environment {env:?}"
            )));
        };
        // An expired token is never served, so it has nothing to vouch for: it is
        // reported as expired, with no identity because none of its claims were
        // verified. Rejection of a token that is still current is an error, not a
        // blank identity: the stored copy is writable by the user's other
        // processes, so nothing in it is trusted until the verifier has accepted it.
        if !token.is_past_expiry(self.bearer)
            && let Verification::Rejected(reason) = self.verify_token(env, &mut token).await?
        {
            return Err(CliCoreError::message(format!(
                "the stored id_token for environment {env:?} failed verification ({reason}); log in again"
            )));
        }
        let mut credential = self.bearer_credential(env, &token)?;
        // Under a verifier the id_token bounds how long the credential is usable
        // as it is, and it commonly expires before the access token. Reporting the
        // earlier expiry tells a reader that the next command will refresh it.
        if self.verifier.is_some()
            && let Some(expiry) = token.earliest_expiry(self.bearer)
        {
            credential.expires_at = rfc3339_secs(expiry);
        }
        Ok(credential)
    }

    async fn logout(&self, env: &str) -> Result<()> {
        self.delete_stored(env).await;
        let mut cache = self.cache.write().await;
        cache.remove(env);
        Ok(())
    }

    async fn list_environments(&self) -> Result<Vec<String>> {
        // Storage backends cannot enumerate, so this asks about the environments the
        // provider knows (declared ones and any cached token) and keeps those the
        // backend really holds a credential for.
        Ok(enumerate::environments_with_credentials(self).await)
    }
}
