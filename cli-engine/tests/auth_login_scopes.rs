//! `auth login --scope` / `--only-scopes` reach the provider with the right
//! scopes and [`ScopeMode`].

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use cli_engine::{AuthProvider, Cli, CliConfig, Credential, CredentialRequest, Result};

/// `(scopes, exclusive)` for each credential request served.
type Seen = Arc<Mutex<Vec<(Vec<String>, bool)>>>;

/// Records `(scopes, exclusive)` for each credential request it serves.
#[derive(Debug, Default)]
struct RecordingProvider {
    seen: Seen,
}

#[async_trait]
impl AuthProvider for RecordingProvider {
    fn name(&self) -> &str {
        "primary"
    }

    async fn get_credential(&self, env: &str, _command: &str, _tier: &str) -> Result<Credential> {
        Ok(Credential {
            token: "token".to_owned(),
            env: env.to_owned(),
            ..Credential::default()
        })
    }

    async fn get_credential_for(&self, req: &CredentialRequest<'_>) -> Result<Credential> {
        if let Ok(mut seen) = self.seen.lock() {
            seen.push((req.meta.scopes.clone(), req.meta.scopes_exclusive()));
        }
        self.get_credential(req.env, req.command, req.tier).await
    }

    async fn status(&self, env: &str) -> Result<Credential> {
        self.get_credential(env, "", "").await
    }

    async fn logout(&self, _env: &str) -> Result<()> {
        Ok(())
    }

    async fn list_environments(&self) -> Result<Vec<String>> {
        Ok(vec!["prod".to_owned()])
    }
}

fn cli_with_recorder() -> (Cli, Seen) {
    let provider = RecordingProvider::default();
    let seen = Arc::clone(&provider.seen);
    let mut cli = Cli::new(CliConfig {
        name: "my-cli".to_owned(),
        short: "Developer tooling".to_owned(),
        app_id: "my-cli".to_owned(),
        ..CliConfig::default()
    });
    cli.register_auth_provider(Arc::new(provider));
    (cli, seen)
}

fn scopes(values: &[&str]) -> Vec<String> {
    values.iter().map(|s| (*s).to_owned()).collect()
}

#[tokio::test]
async fn scope_flags_stay_additive() {
    let (cli, seen) = cli_with_recorder();
    let output = cli
        .run([
            "my-cli", "auth", "login", "--env", "prod", "--scope", "a", "--scope", "b", "--output",
            "json",
        ])
        .await;

    assert_eq!(output.exit_code, 0, "{}", output.rendered);
    let seen = seen.lock().expect("lock");
    assert_eq!(*seen, vec![(scopes(&["a", "b"]), false)]);
}

#[tokio::test]
async fn only_scopes_requests_an_exclusive_set() {
    let (cli, seen) = cli_with_recorder();
    let output = cli
        .run([
            "my-cli",
            "auth",
            "login",
            "--env",
            "prod",
            "--only-scopes",
            "a",
            "--only-scopes",
            "b",
            "--output",
            "json",
        ])
        .await;

    assert_eq!(output.exit_code, 0, "{}", output.rendered);
    let seen = seen.lock().expect("lock");
    assert_eq!(*seen, vec![(scopes(&["a", "b"]), true)]);
}

#[tokio::test]
async fn only_scopes_conflicts_with_scope() {
    let (cli, seen) = cli_with_recorder();
    let output = cli
        .run([
            "my-cli",
            "auth",
            "login",
            "--env",
            "prod",
            "--scope",
            "a",
            "--only-scopes",
            "b",
            "--output",
            "json",
        ])
        .await;

    assert_ne!(output.exit_code, 0);
    assert!(seen.lock().expect("lock").is_empty());
}

#[tokio::test]
async fn only_scopes_with_a_blank_value_is_rejected_without_logging_in() {
    for blank in ["", "   "] {
        let (cli, seen) = cli_with_recorder();
        let output = cli
            .run([
                "my-cli",
                "auth",
                "login",
                "--env",
                "prod",
                "--only-scopes",
                blank,
                "--output",
                "json",
            ])
            .await;

        assert_ne!(output.exit_code, 0, "{blank:?}");
        assert!(
            output.rendered.contains("--only-scopes needs at least one"),
            "{blank:?}"
        );
        assert!(seen.lock().expect("lock").is_empty(), "{blank:?}");
    }
}
