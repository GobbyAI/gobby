//! Changes a datastore password so that a crash at any point leaves one that works.

use std::path::Path;
use std::time::Duration;

use gobby_core::child::{CancelSignal, ProviderEnvironment};

/// Why a rotation did not finish. No text holds a password, a verifier or a database URL.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum RotationError {
    /// The command does not fit this machine: exit 2.
    #[error("{0}")]
    Usage(String),
    #[error("{0}")]
    Failed(String),
}

/// The rotation of the hub role's password.
pub struct PostgresRotation<'a> {
    pub home: &'a Path,
    /// Searched for libpq settings that would send the change somewhere else.
    pub environment: &'a ProviderEnvironment,
    /// How long another holder of the managed-services lock is waited for.
    pub lock_limit: Duration,
    /// How long connecting, `ALTER ROLE` and `COMMIT` may take together.
    pub alter_limit: Duration,
}

impl PostgresRotation<'_> {
    pub async fn run(&self, _cancel: &CancelSignal) -> Result<(), RotationError> {
        Err(RotationError::Failed("not written yet".to_owned()))
    }
}

/// Where the FalkorDB password is kept: the hub's secret store and settings.
pub trait FalkorDbStore: Sync {
    /// Stores the secret, and the endpoint that belongs to it, in one change.
    fn store_password(&self, password: &str) -> impl Future<Output = Result<(), String>> + Send;
}

/// Stores a new FalkorDB password. The container keeps its own until it is started again.
pub async fn rotate_falkordb(
    _home: &Path,
    _store: &impl FalkorDbStore,
) -> Result<(), RotationError> {
    Err(RotationError::Failed("not written yet".to_owned()))
}
