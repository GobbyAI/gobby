//! The runtime-grant caller class: the binding a family declares for the runtime-grant routes
//! it serves, and the caller admission attaches once a presented grant passes Python's
//! `AuthService.authenticate` grant branch (auth_service.py:362-411).
//!
//! Stub surface: the frozen symbols exist, and none of them decides anything yet. No row is
//! claimed or matched and no capability matches.

use axum::http::Method;
use axum::http::request::Parts;

use super::AgentClaims;
use crate::grant::{GrantBundle, GrantPrincipal};

/// The code of the typed 503 a bound grant route answers when an authority it must read
/// cannot be read: the signing key file, agent liveness, session-selector resolution for an
/// agent bearer, or the revocation lookup.
pub const RUNTIME_GRANT_AUTHORITY_UNAVAILABLE: &str = "runtime_grant_authority_unavailable";

/// A brokered operation a route requires, Python's `BrokerOperation`. `kind` is Python's
/// `name`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BrokerOperation {
    /// The operation name.
    pub kind: &'static str,
    /// The operation's HTTP method.
    pub method: &'static str,
    /// The operation's path.
    pub path: &'static str,
}

/// The capability a route requires of a presented grant, Python's `RequiredCapability`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RequiredCapability {
    /// The capability field of the grant: `postgres`, `falkordb`, `qdrant`, `embed`,
    /// `text_generate`, `tool_chat` or `audio_transcribe`.
    pub name: &'static str,
    /// The mode the capability must have, if any.
    pub mode: Option<&'static str>,
    /// The brokered operation the capability must carry, if any.
    pub operation: Option<BrokerOperation>,
}

/// One runtime-grant route a family binds, Python's `GrantRoute`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantRequirement {
    /// The route's method.
    pub method: Method,
    /// The route's path, as `_GRANT_ROUTES` names it.
    pub path: &'static str,
    /// Whether the route has effects.
    pub effectful: bool,
    /// The capability the route requires.
    pub required: RequiredCapability,
}

/// The credential that presented an admitted grant, as Python's `_accepted_bearer` read it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GrantBearer {
    /// A verified front-door identity, or a valid class A session cookie.
    Operator {
        /// The user the identity or the session belongs to.
        user_id: Option<String>,
        /// The machine of a front-door identity.
        machine_id: Option<String>,
        /// The key id of a front-door identity.
        key_id: Option<String>,
    },
    /// A loopback caller presenting the break-glass header.
    BreakGlass,
    /// A verified, live agent bearer.
    Agent(AgentClaims),
}

/// A caller admitted on a bound runtime-grant route.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeGrantCaller {
    /// The principal of the presented grant.
    pub principal: GrantPrincipal,
    /// The presented grant, checked against the route's requirement.
    pub grant: GrantBundle,
    /// The credential that presented it.
    pub bearer: GrantBearer,
}

impl RuntimeGrantCaller {
    /// Stub: no bearer project yet.
    pub fn bearer_project(&self) -> Option<&str> {
        None
    }
}

/// Stub: claims no request.
pub fn claims_row(_parts: &Parts, _rows: &[GrantRequirement]) -> bool {
    false
}

/// Stub: matches no request.
pub fn row_matches(_row: &GrantRequirement, _method: &Method, _path: &str) -> bool {
    false
}

/// Stub: matches no capability.
pub fn capability_matches(_grant: &GrantBundle, _required: &RequiredCapability) -> bool {
    false
}
