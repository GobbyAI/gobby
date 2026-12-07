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

/// Python's `ComposerReleaseError("self_release")` message.
pub const SELF_RELEASE: &str = "A session cannot release its own composer";

/// Whether the caller names the target session: Python's string equality, widened so that
/// two spellings of one UUID also count as the same session.
pub fn is_self_release(caller_session_id: Option<&str>, session_id: &str) -> bool {
    caller_session_id.is_some_and(|caller| {
        caller == session_id
            || matches!(
                (uuid::Uuid::parse_str(caller), uuid::Uuid::parse_str(session_id)),
                (Ok(caller), Ok(target)) if caller == target
            )
    })
}
