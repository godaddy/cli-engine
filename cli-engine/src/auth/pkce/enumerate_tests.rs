//! Listing the environments that hold a credential, across a simulated restart, for
//! each storage backend `auth status` can end up on.

use std::sync::Arc;

use super::{
    PkceAuthProvider, test_provider,
    tests::{MemoryStorage, valid_token},
};
use crate::auth::{
    AuthProvider, Dispatcher,
    storage::{CredentialKey, CredentialStorage},
};
use crate::config::CredentialStore;
use crate::environments::{EnvTable, Environments};

fn declared(names: &[&str]) -> Arc<Environments> {
    let mut environments = Environments::new(names.first().copied().unwrap_or("prod"));
    for name in names {
        environments = environments.with_environment(*name, EnvTable::new());
    }
    Arc::new(environments)
}

/// A provider over `storage` that knows `names`. Each call builds a brand-new
/// provider, so what carries from one to the next is exactly what a restart would
/// keep: the backend.
fn provider_on(storage: &Arc<dyn CredentialStorage>, names: &[&str]) -> PkceAuthProvider {
    test_provider()
        .with_app_id("app")
        .with_storage(storage.clone())
        .with_environments(declared(names))
}

fn memory() -> Arc<dyn CredentialStorage> {
    Arc::new(MemoryStorage::default())
}

async fn listed(provider: &PkceAuthProvider) -> Vec<String> {
    let mut envs = provider.list_environments().await.expect("list");
    envs.sort();
    envs
}

#[tokio::test]
async fn declared_environments_with_a_credential_are_listed_after_a_restart() {
    let storage = memory();
    let first = provider_on(&storage, &["dev", "prod", "test"]);
    first
        .save_stored("dev", &valid_token("a"))
        .await
        .expect("save");
    first
        .save_stored("prod", &valid_token("b"))
        .await
        .expect("save");
    drop(first);

    // A new provider has an empty cache; only the backend carries over.
    let restarted = provider_on(&storage, &["dev", "prod", "test"]);
    assert_eq!(listed(&restarted).await, ["dev", "prod"]);
}

#[tokio::test]
async fn a_logged_out_environment_leaves_the_listing_after_a_restart() {
    let storage = memory();
    let provider = provider_on(&storage, &["dev", "prod"]);
    for env in ["dev", "prod"] {
        provider
            .save_stored(env, &valid_token(env))
            .await
            .expect("save");
    }
    provider.logout("dev").await.expect("logout");
    assert_eq!(listed(&provider).await, ["prod"]);
    assert_eq!(
        listed(&provider_on(&storage, &["dev", "prod"])).await,
        ["prod"]
    );
}

#[tokio::test]
async fn a_credential_deleted_outside_the_cli_is_not_listed() {
    let storage = memory();
    let provider = provider_on(&storage, &["dev", "prod"]);
    for env in ["dev", "prod"] {
        provider
            .save_stored(env, &valid_token(env))
            .await
            .expect("save");
    }
    storage
        .delete(&CredentialKey::new("app", "test", "dev"))
        .await;
    assert_eq!(
        listed(&provider_on(&storage, &["dev", "prod"])).await,
        ["prod"]
    );
}

#[tokio::test]
async fn a_credential_under_an_undeclared_environment_is_not_found() {
    // The honest limit of probing: with nothing naming the environment there is
    // nothing to ask the backend about.
    let storage = memory();
    let token = serde_json::to_string(&valid_token("old")).expect("serialize");
    storage
        .save(&CredentialKey::new("app", "test", "prod"), &token)
        .await
        .expect("seed");
    assert!(listed(&provider_on(&storage, &["dev"])).await.is_empty());
    assert_eq!(
        listed(&provider_on(&storage, &["dev", "prod"])).await,
        ["prod"]
    );
}

#[tokio::test]
async fn a_provider_with_no_declared_environments_lists_nothing_after_a_restart() {
    let storage = memory();
    let first = test_provider()
        .with_app_id("app")
        .with_storage(storage.clone());
    first
        .save_stored("prod", &valid_token("a"))
        .await
        .expect("save");
    let restarted = test_provider()
        .with_app_id("app")
        .with_storage(storage.clone());
    assert!(listed(&restarted).await.is_empty());
}

#[tokio::test]
async fn a_cached_token_for_a_stored_environment_is_listed_once() {
    let storage = memory();
    let provider = provider_on(&storage, &["dev"]);
    provider
        .save_stored("dev", &valid_token("a"))
        .await
        .expect("save");
    provider.store_cached_token("dev", valid_token("a")).await;
    assert_eq!(listed(&provider).await, ["dev"]);
}

#[tokio::test]
async fn a_stored_environment_this_process_holds_a_token_for_is_listed_though_undeclared() {
    // Declared environments are the ones a restart can find; one this process has
    // used is known regardless.
    let storage = memory();
    let provider = provider_on(&storage, &["prod"]);
    provider
        .save_stored("sandbox", &valid_token("a"))
        .await
        .expect("save");
    provider
        .store_cached_token("sandbox", valid_token("a"))
        .await;
    assert_eq!(listed(&provider).await, ["sandbox"]);
    assert!(
        listed(&provider_on(&storage, &["prod"])).await.is_empty(),
        "a restarted process only knows the declared ones"
    );
}

#[tokio::test]
async fn providers_sharing_a_backend_do_not_see_each_others_environments() {
    let storage = memory();
    let make = |name: &str| {
        PkceAuthProvider::new(name, "https://x/auth", "https://x/token", "c", &["openid"])
            .with_app_id("app")
            .with_storage(storage.clone())
            .with_environments(declared(&["b-c", "c"]))
    };
    // `a` with env `b-c` and `a-b` with env `c` read the same as a file name.
    make("a")
        .save_stored("b-c", &valid_token("1"))
        .await
        .expect("save");
    make("a-b")
        .save_stored("c", &valid_token("2"))
        .await
        .expect("save");

    assert_eq!(listed(&make("a")).await, ["b-c"]);
    assert_eq!(listed(&make("a-b")).await, ["c"]);
}

#[tokio::test]
async fn apps_sharing_a_backend_do_not_see_each_others_environments() {
    let storage = memory();
    let one = provider_on(&storage, &["dev"]);
    one.save_stored("dev", &valid_token("1"))
        .await
        .expect("save");
    let two = test_provider()
        .with_app_id("other-app")
        .with_storage(storage.clone())
        .with_environments(declared(&["dev"]));
    assert!(listed(&two).await.is_empty());
}

#[tokio::test]
async fn auth_status_across_all_providers_lists_stored_environments_after_a_restart() {
    let storage = memory();
    provider_on(&storage, &["dev", "prod"])
        .save_stored("prod", &valid_token("a"))
        .await
        .expect("save");

    let mut dispatcher = Dispatcher::new();
    dispatcher.register(Arc::new(provider_on(&storage, &["dev", "prod"])));
    let statuses = dispatcher.all_statuses().await;
    assert_eq!(statuses.len(), 1, "{statuses:?}");
    assert_eq!(statuses[0].env, "prod");
    assert_eq!(
        statuses[0].credential.as_ref().expect("credential").token,
        "a"
    );
}

#[tokio::test]
// The guard serializes the process-wide config directory across the awaits below.
#[allow(clippy::await_holding_lock)]
async fn the_file_backend_lists_environments_after_a_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let _lock = crate::config::test_env::lock();
    let _env = crate::config::test_env::EnvVarGuard::set("XDG_CONFIG_HOME", Some(dir.path()));
    let file_provider = || {
        test_provider()
            .with_app_id("app")
            .with_credential_store(CredentialStore::File)
            .with_environments(declared(&["dev", "prod"]))
    };

    let first = file_provider();
    first
        .save_stored("dev", &valid_token("a"))
        .await
        .expect("save");
    first
        .save_stored("prod", &valid_token("b"))
        .await
        .expect("save");
    drop(first);
    assert_eq!(listed(&file_provider()).await, ["dev", "prod"]);

    file_provider().logout("dev").await.expect("logout");
    assert_eq!(listed(&file_provider()).await, ["prod"]);
}

/// What `AutoStorage` does, with the keychain replaced by a switchable fake: while
/// the keychain is up, reads and writes go to it and the file copy is dropped; while
/// it is down, they fall back to the file. Modelled here because the real keychain is
/// not available to tests.
#[derive(Debug)]
struct SwitchableStorage {
    keychain: MemoryStorage,
    file: MemoryStorage,
    keychain_up: std::sync::atomic::AtomicBool,
}

impl SwitchableStorage {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            keychain: MemoryStorage::default(),
            file: MemoryStorage::default(),
            keychain_up: std::sync::atomic::AtomicBool::new(true),
        })
    }

    fn set_keychain(&self, up: bool) {
        self.keychain_up
            .store(up, std::sync::atomic::Ordering::SeqCst);
    }

    fn up(&self) -> bool {
        self.keychain_up.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl CredentialStorage for SwitchableStorage {
    async fn load(&self, key: &CredentialKey<'_>) -> Option<String> {
        if self.up() {
            self.keychain.load(key).await
        } else {
            self.file.load(key).await
        }
    }

    async fn save(&self, key: &CredentialKey<'_>, value: &str) -> crate::Result<()> {
        if self.up() {
            self.keychain.save(key, value).await?;
            self.file.delete(key).await;
            Ok(())
        } else {
            self.file.save(key, value).await
        }
    }

    async fn delete(&self, key: &CredentialKey<'_>) {
        self.keychain.delete(key).await;
        self.file.delete(key).await;
    }
}

#[tokio::test]
async fn listing_matches_what_can_be_loaded_when_the_keychain_goes_away_and_returns() {
    let backend = SwitchableStorage::new();
    let storage: Arc<dyn CredentialStorage> = backend.clone();
    let names = ["dev", "prod"];

    provider_on(&storage, &names)
        .save_stored("prod", &valid_token("a"))
        .await
        .expect("save");
    assert_eq!(listed(&provider_on(&storage, &names)).await, ["prod"]);

    // No keychain: the keychain's credential cannot be read, so it is not listed
    // rather than listed and then not loadable.
    backend.set_keychain(false);
    assert!(listed(&provider_on(&storage, &names)).await.is_empty());

    // A login in that state lands in the file, and is listed.
    provider_on(&storage, &names)
        .save_stored("dev", &valid_token("b"))
        .await
        .expect("save");
    assert_eq!(listed(&provider_on(&storage, &names)).await, ["dev"]);

    // The keychain returns: its own credential is listed again, the file's is not,
    // matching what `load` returns for each.
    backend.set_keychain(true);
    assert_eq!(listed(&provider_on(&storage, &names)).await, ["prod"]);
}

#[tokio::test]
async fn a_reachable_empty_keychain_lists_nothing() {
    let storage: Arc<dyn CredentialStorage> = SwitchableStorage::new();
    assert!(
        listed(&provider_on(&storage, &["dev", "prod"]))
            .await
            .is_empty()
    );
}
