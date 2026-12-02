//! The runtime-grant caller class: the binding a family declares for the runtime-grant routes
//! it serves, and the caller admission attaches once a presented grant passes Python's
//! `AuthService.authenticate` grant branch (auth_service.py:362-411).
//!
//! A family binds a route by returning a [`GrantRequirement`] from
//! `RouteFamily::grant_requirements`. The front door admits a bound route's caller as
//! [`super::Caller::RuntimeGrant`] only while the declaring family serves the route natively,
//! and the family claims every request on its bound rows, refusals included, with
//! [`claims_row`].

use std::fmt;

use axum::http::Method;
use axum::http::request::Parts;

use super::AgentClaims;
use crate::grant::{
    AiCapability, FalkorCapability, GrantBundle, GrantPrincipal, PostgresCapability,
    QdrantCapability,
};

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

/// A caller admitted on a bound runtime-grant route. Its `Debug` names the principal and the
/// bearer and never the grant, whose direct capabilities carry credentials.
#[derive(Clone, PartialEq, Eq)]
pub struct RuntimeGrantCaller {
    /// The principal of the presented grant.
    pub principal: GrantPrincipal,
    /// The presented grant, checked against the route's requirement.
    pub grant: GrantBundle,
    /// The credential that presented it.
    pub bearer: GrantBearer,
}

impl fmt::Debug for RuntimeGrantCaller {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RuntimeGrantCaller")
            .field("principal", &self.principal)
            .field("grant", &format_args!("<redacted>"))
            .field("bearer", &self.bearer)
            .finish()
    }
}

impl RuntimeGrantCaller {
    /// `Some(claims.project_id)` when a verified agent bearer presented the grant.
    pub fn bearer_project(&self) -> Option<&str> {
        match &self.bearer {
            GrantBearer::Agent(claims) => Some(claims.project_id.as_str()),
            GrantBearer::Operator { .. } | GrantBearer::BreakGlass => None,
        }
    }
}

/// Whether the request of `parts` names one of `rows`, whatever its caller class. A family
/// claims every request on its bound rows with this, so a refused grant is answered natively.
pub fn claims_row(parts: &Parts, rows: &[GrantRequirement]) -> bool {
    rows.iter()
        .any(|row| row_matches(row, &parts.method, parts.uri.path()))
}

/// Whether `method` and the decoded `path` name `row`, as Python's `match_grant_route` matches:
/// segment for segment after stripping the outer slashes, `*` matching any one segment, and a
/// path with an empty segment matching nothing.
pub fn row_matches(row: &GrantRequirement, method: &Method, path: &str) -> bool {
    if !row.method.as_str().eq_ignore_ascii_case(method.as_str()) {
        return false;
    }
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    if segments.iter().any(|segment| segment.is_empty()) {
        return false;
    }
    let template: Vec<&str> = row.path.trim_matches('/').split('/').collect();
    template.len() == segments.len()
        && template
            .iter()
            .zip(&segments)
            .all(|(part, segment)| *part == "*" || part == segment)
}

/// Python's `_capability_matches`: whether `grant` carries the capability `required` names, in
/// its mode, with its brokered operation. An unknown capability name never matches.
pub fn capability_matches(grant: &GrantBundle, required: &RequiredCapability) -> bool {
    let capabilities = &grant.capabilities;
    let (mode, operations) = match required.name {
        "postgres" => postgres_mode(&capabilities.postgres),
        "falkordb" => falkor_mode(&capabilities.falkordb),
        "qdrant" => qdrant_mode(&capabilities.qdrant),
        "embed" => (ai_mode(&capabilities.embed), None),
        "text_generate" => (ai_mode(&capabilities.text_generate), None),
        "tool_chat" => (ai_mode(&capabilities.tool_chat), None),
        "audio_transcribe" => (ai_mode(&capabilities.audio_transcribe), None),
        _ => return false,
    };
    if required.mode.is_some_and(|wanted| wanted != mode) {
        return false;
    }
    let Some(operation) = required.operation else {
        return mode != "unavailable";
    };
    match mode {
        "unavailable" => false,
        "brokered" => operations.is_some_and(|operations| {
            operations.iter().any(|offered| {
                offered.name == operation.kind
                    && offered.method == operation.method
                    && offered.path == operation.path
            })
        }),
        _ => true,
    }
}

type Offered<'a> = Option<&'a [crate::grant::BrokerOperation]>;

fn postgres_mode(capability: &PostgresCapability) -> (&'static str, Offered<'_>) {
    match capability {
        PostgresCapability::Direct { .. } => ("direct", None),
        PostgresCapability::Brokered { operations } => ("brokered", Some(operations)),
        PostgresCapability::Unavailable {} => ("unavailable", None),
    }
}

fn falkor_mode(capability: &FalkorCapability) -> (&'static str, Offered<'_>) {
    match capability {
        FalkorCapability::Direct { .. } => ("direct", None),
        FalkorCapability::Brokered { operations } => ("brokered", Some(operations)),
        FalkorCapability::Unavailable {} => ("unavailable", None),
    }
}

fn qdrant_mode(capability: &QdrantCapability) -> (&'static str, Offered<'_>) {
    match capability {
        QdrantCapability::Direct { .. } => ("direct", None),
        QdrantCapability::Brokered { operations } => ("brokered", Some(operations)),
        QdrantCapability::Unavailable {} => ("unavailable", None),
    }
}

fn ai_mode(capability: &AiCapability) -> &'static str {
    match capability {
        AiCapability::Daemon {} => "daemon",
        AiCapability::Unavailable {} => "unavailable",
    }
}
