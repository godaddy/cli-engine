//! `auth login --scope` / `--only-scopes` reach the provider with the right
//! scopes and [`ScopeMode`].

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use cli_engine::{
    AuthProvider, Cli, CliConfig, Credential, CredentialRequest, Dispatcher, Result, ScopeMode,
};

/// `(scopes, exclusive)` for each credential request served.
type Seen = Arc<Mutex<Vec<(Vec<String>, bool)>>>;

/// Records `(scopes, exclusive)` for each credential request it serves, and how
/// many times it was logged out.
#[derive(Debug, Default)]
struct RecordingProvider {
    seen: Seen,
    /// How many times the credential was cleared.
    logouts: Arc<Mutex<usize>>,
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
        if let Ok(mut logouts) = self.logouts.lock() {
            *logouts += 1;
        }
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

/// Rejected input must not cost a valid session: the programmatic entry point
/// validates before it logs out.
#[tokio::test]
async fn a_blank_exclusive_login_is_refused_before_the_credential_is_cleared() {
    let provider = RecordingProvider::default();
    let seen = Arc::clone(&provider.seen);
    let logouts = Arc::clone(&provider.logouts);
    let mut dispatcher = Dispatcher::new();
    dispatcher.register(Arc::new(provider));

    for blank in [vec![], scopes(&[""]), scopes(&["  "])] {
        let err = dispatcher
            .login_with_scope_mode("primary", "prod", &blank, ScopeMode::Exclusive)
            .await
            .expect_err("a blank exclusive request is refused");
        assert!(err.to_string().contains("at least one scope"), "{blank:?}");
    }
    assert_eq!(
        *logouts.lock().expect("lock"),
        0,
        "the session must survive"
    );
    assert!(seen.lock().expect("lock").is_empty(), "and no login starts");
}

#[tokio::test]
async fn a_named_exclusive_login_logs_out_then_requests_once() {
    let provider = RecordingProvider::default();
    let seen = Arc::clone(&provider.seen);
    let logouts = Arc::clone(&provider.logouts);
    let mut dispatcher = Dispatcher::new();
    dispatcher.register(Arc::new(provider));

    dispatcher
        .login_with_scope_mode("primary", "prod", &scopes(&["a"]), ScopeMode::Exclusive)
        .await
        .expect("login");

    assert_eq!(*logouts.lock().expect("lock"), 1);
    assert_eq!(*seen.lock().expect("lock"), vec![(scopes(&["a"]), true)]);
}

/// Every spelling of the same list reaches the provider as the same scopes, with
/// padding and separators stripped, for both flags.
#[tokio::test]
async fn scope_flags_accept_commas_spaces_and_padding() {
    let spellings: [&[&str]; 6] = [
        &["a,b"],
        &["a b"],
        &["a, b"],
        &[" a ", "  b"],
        &["a", "b"],
        &["a,", ",b", " "],
    ];
    for flag in ["--scope", "--only-scopes"] {
        for values in spellings {
            let (cli, seen) = cli_with_recorder();
            let mut argv = vec!["my-cli", "auth", "login", "--env", "prod"];
            for value in values {
                argv.push(flag);
                argv.push(value);
            }
            argv.extend(["--output", "json"]);

            let output = cli.run(argv).await;

            assert_eq!(
                output.exit_code, 0,
                "{flag} {values:?}: {}",
                output.rendered
            );
            let exclusive = flag == "--only-scopes";
            assert_eq!(
                *seen.lock().expect("lock"),
                vec![(scopes(&["a", "b"]), exclusive)],
                "{flag} {values:?}"
            );
        }
    }
}

#[tokio::test]
async fn only_scopes_made_of_separators_alone_is_rejected() {
    for blank in [",", " , ,", ",,"] {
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
        assert!(seen.lock().expect("lock").is_empty(), "{blank:?}");
    }
}

/// A library caller passing a whitespace-joined string means a list. Left whole
/// it would be requested as several scopes but verified as one that can never
/// be granted.
#[tokio::test]
async fn a_whitespace_joined_scope_string_is_split_for_library_callers() {
    let provider = RecordingProvider::default();
    let seen = Arc::clone(&provider.seen);
    let mut dispatcher = Dispatcher::new();
    dispatcher.register(Arc::new(provider));

    dispatcher
        .login_with_scope_mode(
            "primary",
            "prod",
            &scopes(&[" a  b", "c\t"]),
            ScopeMode::Exclusive,
        )
        .await
        .expect("login");

    assert_eq!(
        *seen.lock().expect("lock"),
        vec![(scopes(&["a", "b", "c"]), true)]
    );
}
