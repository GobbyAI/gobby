//! Dormant startup reconciliation for the Skills registry.

use std::path::Path;

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use uuid::Uuid;

use crate::registry::Registry;

impl Registry {
    /// Reconcile bundled Skills from bundle-relative keys and embedded bytes.
    pub async fn reconcile_bundled_skills<'a>(
        &self,
        _assets: impl IntoIterator<Item = (&'a str, &'a [u8])>,
    ) -> Result<(), DomainError> {
        Err(DomainError::new(
            DomainErrorClass::Unavailable,
            "Bundled Skills startup reconciliation is unavailable",
        ))
    }

    /// Reconcile a project from its already-admitted checkout.
    pub async fn reconcile_project_skills(
        &self,
        _project_id: Uuid,
        _checkout: &Path,
    ) -> Result<(), DomainError> {
        Err(DomainError::new(
            DomainErrorClass::Unavailable,
            "Project Skills startup reconciliation is unavailable",
        ))
    }
}
