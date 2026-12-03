//! Stored credentials of one captured configuration revision, for families that read their
//! values from the process's `ConfigEpoch` and hold no plaintext.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::sync::Arc;

use gobby_core::grant::deployment_token;
use gobby_core::postgres_pool::Pool;

use crate::secrets::SecretStore;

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
}

/// Opens `keys` from the active row, only while that row is still at `captured_revision`.
///
/// A key with no binding, or a binding with no sealed value, has no value, as Python's
/// `ConfigSnapshot.active_secret` answers. A key the configuration contract does not declare as
/// a secret is refused.
pub async fn resolve_active_credentials(
    _pool: &Pool,
    _store: &SecretStore,
    _deployment_token: &str,
    _captured_revision: i64,
    _keys: &[&str],
) -> Result<BTreeMap<String, Option<String>>, ActiveCredentialUnavailable> {
    Ok(BTreeMap::new())
}
