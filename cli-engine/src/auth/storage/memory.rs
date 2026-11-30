//! An in-memory [`CredentialStorage`] for tests.

use std::{collections::BTreeMap, sync::Mutex};

use async_trait::async_trait;

use super::{CredentialKey, CredentialStorage};
use crate::Result;

/// A [`CredentialStorage`] that keeps everything in memory and never persists.
///
/// It exists so code that stores credentials can be tested without touching the
/// system keychain or the user's config directory: inject one with
/// `PkceAuthProvider::with_storage` (with the `pkce-auth` feature), or hand it to
/// anything else that takes a [`CredentialStorage`], and keep an
/// [`Arc`](std::sync::Arc) of it to inspect what was stored. Nothing survives the
/// value, and separate instances share nothing, so tests cannot affect each other
/// through it. Keys are compared as `(app_id, provider, env)`, so names containing
/// `/` or `-` cannot collide the way they could in a path.
///
/// Do not use it outside tests: credentials held here are lost when the process
/// exits and are not protected in any way.
///
/// # Examples
///
/// ```
/// # async fn demo() {
/// use cli_engine::{CredentialKey, CredentialStorage, MemoryStorage};
///
/// let storage = MemoryStorage::new();
/// let key = CredentialKey::new("my-cli", "primary", "dev");
/// storage.save(&key, r#"{"token":"abc"}"#).await.unwrap();
/// assert_eq!(storage.load(&key).await.as_deref(), Some(r#"{"token":"abc"}"#));
/// assert_eq!(storage.list().await.unwrap(), ["dev"]);
///
/// storage.delete(&key).await;
/// assert_eq!(storage.load(&key).await, None);
/// # }
/// ```
///
/// Injected into a provider under test, keeping a handle to look inside:
///
/// ```
/// # #[cfg(feature = "pkce-auth")]
/// # {
/// use std::sync::Arc;
/// use cli_engine::{CredentialKey, MemoryStorage};
/// use cli_engine::auth::pkce::PkceAuthProvider;
///
/// let storage = Arc::new(MemoryStorage::new());
/// let provider = PkceAuthProvider::new(
///     "primary",
///     "https://idp.example.com/authorize",
///     "https://idp.example.com/token",
///     "my-client-id",
///     &["openid"],
/// )
/// .with_app_id("my-cli")
/// .with_storage(storage.clone());
/// // ... drive a login in the test; the credential lands in `storage`, at
/// // `CredentialKey::new("my-cli", "primary", <env>)`.
/// # let _ = (provider, CredentialKey::new("my-cli", "primary", "dev"));
/// # }
/// ```
#[derive(Debug, Default)]
pub struct MemoryStorage {
    entries: Mutex<BTreeMap<(String, String, String), String>>,
}

impl MemoryStorage {
    /// Creates an empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn entry_key(key: &CredentialKey<'_>) -> (String, String, String) {
        (
            key.app_id.to_owned(),
            key.provider.to_owned(),
            key.env.to_owned(),
        )
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<(String, String, String), String>> {
        // A panic in another test while it held the lock must not fail this one.
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[async_trait]
impl CredentialStorage for MemoryStorage {
    async fn load(&self, key: &CredentialKey<'_>) -> Option<String> {
        self.lock().get(&Self::entry_key(key)).cloned()
    }

    async fn save(&self, key: &CredentialKey<'_>, value: &str) -> Result<()> {
        self.lock().insert(Self::entry_key(key), value.to_owned());
        Ok(())
    }

    async fn delete(&self, key: &CredentialKey<'_>) {
        self.lock().remove(&Self::entry_key(key));
    }

    /// The distinct environment names that hold a credential, across every app and
    /// provider, sorted.
    async fn list(&self) -> Result<Vec<String>> {
        let mut environments: Vec<String> =
            self.lock().keys().map(|(_, _, env)| env.clone()).collect();
        environments.sort();
        environments.dedup();
        Ok(environments)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn key<'key>(app: &'key str, provider: &'key str, env: &'key str) -> CredentialKey<'key> {
        CredentialKey::new(app, provider, env)
    }

    #[tokio::test]
    async fn saving_then_loading_round_trips_and_delete_removes() {
        let storage = MemoryStorage::new();
        let k = key("app", "prov", "dev");
        assert_eq!(storage.load(&k).await, None);
        storage.save(&k, "one").await.expect("save");
        assert_eq!(storage.load(&k).await.as_deref(), Some("one"));
        storage.save(&k, "two").await.expect("overwrite");
        assert_eq!(storage.load(&k).await.as_deref(), Some("two"));
        storage.delete(&k).await;
        assert_eq!(storage.load(&k).await, None);
        storage.delete(&k).await; // deleting what is not there is not an error
    }

    #[tokio::test]
    async fn separate_instances_share_nothing() {
        let (a, b) = (MemoryStorage::new(), MemoryStorage::new());
        let k = key("app", "prov", "dev");
        a.save(&k, "secret").await.expect("save");
        assert_eq!(b.load(&k).await, None);
        assert!(b.list().await.expect("list").is_empty());
    }

    #[tokio::test]
    async fn keys_that_would_collide_in_a_path_stay_apart() {
        let storage = MemoryStorage::new();
        // Both read `a-b-c` joined with `-` or `/`.
        storage
            .save(&key("app", "a", "b-c"), "first")
            .await
            .expect("save");
        storage
            .save(&key("app", "a-b", "c"), "second")
            .await
            .expect("save");
        storage
            .save(&key("app/a", "b", "c"), "third")
            .await
            .expect("save");
        assert_eq!(
            storage.load(&key("app", "a", "b-c")).await.as_deref(),
            Some("first")
        );
        assert_eq!(
            storage.load(&key("app", "a-b", "c")).await.as_deref(),
            Some("second")
        );
        assert_eq!(
            storage.load(&key("app/a", "b", "c")).await.as_deref(),
            Some("third")
        );
    }

    #[tokio::test]
    async fn the_same_provider_and_env_under_two_apps_are_two_credentials() {
        let storage = MemoryStorage::new();
        storage
            .save(&key("app-one", "prov", "dev"), "one")
            .await
            .expect("save");
        assert_eq!(storage.load(&key("app-two", "prov", "dev")).await, None);
        storage
            .save(&key("app-two", "prov", "dev"), "two")
            .await
            .expect("save");
        storage.delete(&key("app-one", "prov", "dev")).await;
        assert_eq!(
            storage
                .load(&key("app-two", "prov", "dev"))
                .await
                .as_deref(),
            Some("two")
        );
    }

    #[tokio::test]
    async fn list_is_sorted_distinct_environments_and_follows_deletes() {
        let storage = MemoryStorage::new();
        for (provider, env) in [("p1", "prod"), ("p1", "dev"), ("p2", "dev"), ("p2", "qa")] {
            storage
                .save(&key("app", provider, env), "x")
                .await
                .expect("save");
        }
        assert_eq!(storage.list().await.expect("list"), ["dev", "prod", "qa"]);
        storage.delete(&key("app", "p1", "dev")).await;
        assert_eq!(
            storage.list().await.expect("list"),
            ["dev", "prod", "qa"],
            "p2 still has dev"
        );
        storage.delete(&key("app", "p2", "dev")).await;
        assert_eq!(storage.list().await.expect("list"), ["prod", "qa"]);
    }

    #[tokio::test]
    async fn it_works_behind_the_trait_object_a_provider_takes() {
        let storage: Arc<dyn CredentialStorage> = Arc::new(MemoryStorage::new());
        let k = key("app", "prov", "dev");
        storage.save(&k, "x").await.expect("save");
        assert_eq!(storage.load(&k).await.as_deref(), Some("x"));
    }

    #[tokio::test]
    async fn a_poisoned_lock_does_not_fail_other_users() {
        let storage = Arc::new(MemoryStorage::new());
        let poisoner = storage.clone();
        drop(
            std::thread::spawn(move || {
                let _held = poisoner.entries.lock().expect("lock");
                std::panic::resume_unwind(Box::new("poison"));
            })
            .join(),
        );
        let k = key("app", "prov", "dev");
        storage.save(&k, "x").await.expect("save after poison");
        assert_eq!(storage.load(&k).await.as_deref(), Some("x"));
    }
}
