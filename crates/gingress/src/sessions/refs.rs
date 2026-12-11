//! Session-reference normalization and the wrapper-originator fence.

use gobby_core::route_family::BoxFut;
use gobby_workflows::event::HookEvent;

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RefResolutionError {
    NotResolved,
    Unavailable,
}

/// The session owner resolves references in the admitted project context.
pub trait SessionRefResolver: Send + Sync {
    fn resolve<'a>(
        &'a self,
        reference: &'a str,
        project_id: Option<&'a str>,
    ) -> BoxFut<'a, Result<String, RefResolutionError>>;
}

/// Normalize eligible wrapper/nested session refs, then refuse a foreign wrapper.
/// The caller supplies only the canonical, machine-bound platform session ID.
pub fn prepare_session_refs<'a>(
    _event: &'a mut HookEvent,
    _own_session: Option<&'a str>,
    _resolver: Option<&'a dyn SessionRefResolver>,
) -> BoxFut<'a, Option<String>> {
    Box::pin(async { None })
}
