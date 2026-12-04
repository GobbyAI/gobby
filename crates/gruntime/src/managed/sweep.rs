//! `rotate_due` (src/gobby/storage/managed_credentials.py:557-610): the periodic sweep that
//! recovers revoked live runs, drains rotation predecessors and rotates principals that are due.

use std::path::Path;
use std::sync::Arc;

use gobby_core::write_fence::WriteFence;

use super::credential::{ManagedCredential, ManagedCredentials};
use super::retry::OwnedGrantSigning;
use super::rotation::RotationError;

/// The `application_name` of the pool one sweep opens for itself.
pub const SWEEP_APPLICATION_NAME: &str = "gobby-gdaemon-rotation";

/// Why a sweep did not complete.
pub type SweepError = Box<dyn std::error::Error + Send + Sync>;

/// The credentials one sweep issued or rotated, in the order it did.
#[derive(Debug, Default)]
pub struct RotationOutcome {
    pub credentials: Vec<ManagedCredential>,
}

/// Not implemented yet: answers an empty sweep.
pub async fn rotate_due(
    _credentials: Arc<ManagedCredentials>,
    _signing: Option<OwnedGrantSigning>,
) -> Result<RotationOutcome, RotationError> {
    Ok(RotationOutcome::default())
}

/// Not implemented yet: answers an empty sweep.
pub async fn rotate_due_on_hub(
    _database_url: &str,
    _home: &Path,
    _fence: Option<&WriteFence>,
) -> Result<RotationOutcome, SweepError> {
    Ok(RotationOutcome::default())
}
