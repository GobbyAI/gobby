//! Dormant publication of a prepared skill refresh.

use std::collections::BTreeMap;

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

/// Acquired document and optional authoritative companion inventory.
pub struct RefreshSource {
    pub document: Vec<u8>,
    /// An absent inventory preserves existing files. An empty inventory clears them.
    pub files: Option<BTreeMap<String, String>>,
}

/// Refresh a stored skill from the supplied source and notify after publication.
pub async fn refresh(
    _pool: &Pool,
    _id: Uuid,
    _acquire: impl AsyncFnOnce() -> Result<RefreshSource, DomainError>,
    _published: impl FnOnce(Uuid),
) -> Result<(), DomainError> {
    Err(DomainError::new(
        DomainErrorClass::Unavailable,
        "Skill refresh unavailable",
    ))
}
