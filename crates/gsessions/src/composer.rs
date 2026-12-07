use std::sync::Arc;

use gobby_core::domain_error::DomainError;
use gobby_core::route_family::BoxFut;

/// Terminal-owner operation that releases the composer of a single session.
pub trait ComposerRelease: Send + Sync {
    fn release<'a>(
        &'a self,
        session_id: &'a str,
        caller_session_id: Option<&'a str>,
    ) -> BoxFut<'a, Result<String, DomainError>>;
}

#[derive(Clone)]
pub struct ComposerReleasePort(pub Arc<dyn ComposerRelease>);
