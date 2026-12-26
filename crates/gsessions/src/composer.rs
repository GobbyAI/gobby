use std::sync::Arc;

use gobby_core::domain_error::DomainError;
use gobby_core::mcp::{ToolCaller, ToolContext};
use gobby_core::route_family::BoxFut;
use uuid::Uuid;

/// The authenticated principal, distinct from the dispatch session or HTTP header.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VerifiedComposerCaller {
    pub session: Uuid,
    pub project: Uuid,
}

impl VerifiedComposerCaller {
    /// The dispatch session must be the credential's session. The dispatch
    /// project selects names and references, so the claim supplies the project
    /// to verify against the caller's own session row.
    pub fn from_context(ctx: &ToolContext) -> Option<Self> {
        let (session_id, project_id) = match ctx.caller.as_ref()? {
            ToolCaller::Session {
                session_id,
                project_id,
                ..
            }
            | ToolCaller::Agent {
                session_id,
                project_id,
                ..
            } => (session_id, project_id),
            _ => return None,
        };
        let session = Uuid::parse_str(session_id).ok()?;
        let project = Uuid::parse_str(project_id).ok()?;
        (Uuid::parse_str(ctx.session_id.as_deref()?.trim()).ok()? == session)
            .then_some(Self { session, project })
    }
}

/// Authority supplied by the admitted HTTP control route. A session header
/// is only a self-release veto, never the source of this authority.
pub struct ComposerOperator(pub(crate) ());

/// Terminal-owner operation that releases the composer of a single session.
pub trait ComposerRelease: Send + Sync {
    fn release_as_operator<'a>(
        &'a self,
        _operator: ComposerOperator,
        session_id: &'a str,
        unverified_header: Option<&'a str>,
    ) -> BoxFut<'a, Result<String, DomainError>> {
        self.release(session_id, unverified_header)
    }

    /// The worker retains its existing protocol. A native owner overrides this method
    /// and requires the verified principal before touching its ledger.
    fn release_verified<'a>(
        &'a self,
        session_id: &'a str,
        caller_session_id: Option<&'a str>,
        _verified: Option<VerifiedComposerCaller>,
    ) -> BoxFut<'a, Result<String, DomainError>> {
        self.release(session_id, caller_session_id)
    }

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
