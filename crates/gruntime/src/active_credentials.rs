//! Stored credentials of one captured configuration revision, for families that read their
//! values from the process's `ConfigEpoch` and hold no plaintext.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::sync::Arc;

use gobby_core::config::is_secret_reference_key;
use gobby_core::grant::deployment_token;
use gobby_core::postgres_pool::Pool;

use crate::config::{ActiveState, SealedBinding, active_state};
use crate::secrets::{SecretError, SecretStore};

/// Why the credentials of a captured revision cannot be read. It names no value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActiveCredentialUnavailable(&'static str);

impl fmt::Display for ActiveCredentialUnavailable {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "active credentials are unavailable: {}", self.0)
    }
}

impl std::error::Error for ActiveCredentialUnavailable {}

/// The `FamilyContext` extension that resolves credentials for this deployment.
pub struct ActiveCredentials {
    pool: Arc<Pool>,
    store: SecretStore,
    token: String,
}

impl ActiveCredentials {
    pub fn new(pool: Arc<Pool>, home: &Path) -> Self {
        Self {
            store: SecretStore::new(Arc::clone(&pool), home.to_owned()),
            pool,
            token: deployment_token(home),
        }
    }

    /// [`resolve_active_credentials`] over this deployment's row.
    pub async fn resolve(
        &self,
        captured_revision: i64,
        keys: &[&str],
    ) -> Result<BTreeMap<String, Option<String>>, ActiveCredentialUnavailable> {
        resolve_active_credentials(
            &self.pool,
            &self.store,
            &self.token,
            captured_revision,
            keys,
        )
        .await
    }

    /// Open declared credentials from a state already read for this deployment.
    pub async fn resolve_captured(
        &self,
        active: &ActiveState,
        keys: &[&str],
    ) -> Result<BTreeMap<String, Option<String>>, ActiveCredentialUnavailable> {
        require_declared_keys(keys)?;
        open_credentials(&self.store, &self.token, active, keys).await
    }

    /// Read the published values and open their credentials from the same row.
    pub async fn capture(
        &self,
        keys: &[&str],
    ) -> Result<(ActiveState, BTreeMap<String, Option<String>>), ActiveCredentialUnavailable> {
        let active = read_active(&self.pool, &self.token, keys).await?;
        let credentials = open_credentials(&self.store, &self.token, &active, keys).await?;
        Ok((active, credentials))
    }
}

/// Opens `keys` from the active row, only while that row is still at `captured_revision`.
///
/// A key with no binding, or a binding with no sealed value, has no value, as Python's
/// `ConfigSnapshot.active_secret` answers. A key the configuration contract does not declare as
/// a secret is refused.
pub async fn resolve_active_credentials(
    pool: &Pool,
    store: &SecretStore,
    deployment_token: &str,
    captured_revision: i64,
    keys: &[&str],
) -> Result<BTreeMap<String, Option<String>>, ActiveCredentialUnavailable> {
    let active = read_active(pool, deployment_token, keys).await?;
    if active.revision != captured_revision {
        return Err(ActiveCredentialUnavailable("the active revision moved"));
    }
    open_credentials(store, deployment_token, &active, keys).await
}

async fn read_active(
    pool: &Pool,
    deployment_token: &str,
    keys: &[&str],
) -> Result<ActiveState, ActiveCredentialUnavailable> {
    require_declared_keys(keys)?;
    active_state(pool, deployment_token)
        .await
        .map_err(|_| ActiveCredentialUnavailable("the active row cannot be read"))?
        .ok_or(ActiveCredentialUnavailable("no active row is published"))
}

fn require_declared_keys(keys: &[&str]) -> Result<(), ActiveCredentialUnavailable> {
    if !keys.iter().all(|key| is_secret_reference_key(key)) {
        return Err(ActiveCredentialUnavailable(
            "a key is not a declared secret",
        ));
    }
    Ok(())
}

async fn open_credentials(
    store: &SecretStore,
    deployment_token: &str,
    active: &ActiveState,
    keys: &[&str],
) -> Result<BTreeMap<String, Option<String>>, ActiveCredentialUnavailable> {
    let mut credentials = BTreeMap::new();
    for key in keys {
        let value = match active.document.active_bindings.get(*key) {
            Some(binding) => open_binding(store, deployment_token, key, binding)
                .await
                .map_err(|_| ActiveCredentialUnavailable("a sealed value does not open"))?
                .map(String::from_utf8)
                .transpose()
                .map_err(|_| ActiveCredentialUnavailable("a sealed value is not text"))?,
            None => None,
        };
        credentials.insert((*key).to_owned(), value);
    }
    Ok(credentials)
}

/// Opens one published binding under its config key, fingerprint and deployment.
pub(crate) async fn open_binding(
    store: &SecretStore,
    token: &str,
    key: &str,
    binding: &SealedBinding,
) -> Result<Option<Vec<u8>>, SecretError> {
    let Some(sealed) = &binding.sealed else {
        return Ok(None);
    };
    let aad = format!("config-binding:{token}:{key}:{}", binding.fingerprint);
    store.open_sealed(sealed, aad.as_bytes()).await.map(Some)
}
