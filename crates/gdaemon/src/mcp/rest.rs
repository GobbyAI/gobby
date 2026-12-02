//! The REST tool routes on the native mount: claim rows on the gateway surface.

use axum::http::Method;
use gobby_core::route_family::{Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim};

/// `GET /api/mcp/tools`.
pub const TOOLS_PATH: &str = "/api/mcp/tools";
/// `POST /api/mcp/tools/call`.
pub const CALL_PATH: &str = "/api/mcp/tools/call";
/// `POST /api/mcp/tools/schema`.
pub const SCHEMA_PATH: &str = "/api/mcp/tools/schema";
/// `GET /api/mcp/{server_name}/tools`.
pub const SERVER_TOOLS_TEMPLATE: &str = "/api/mcp/{}/tools";
/// `POST /api/mcp/{server_name}/tools/{tool_name}`.
pub const PER_TOOL_TEMPLATE: &str = "/api/mcp/{}/tools/{}";

/// A REST row: after the refusal gate and authentication, from any peer.
const fn row(method: Option<Method>, path: PathMatch, kind: Kind) -> RouteClaim {
    RouteClaim {
        method,
        path,
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind,
    }
}

/// The five REST rows, each path's upgrade-only row first. Declared; no surface registers
/// them yet.
pub static REST_CLAIMS: &[RouteClaim] = &[
    row(None, PathMatch::Exact(TOOLS_PATH), Kind::UpgradeOnly),
    row(Some(Method::GET), PathMatch::Exact(TOOLS_PATH), Kind::Any),
    row(None, PathMatch::Exact(CALL_PATH), Kind::UpgradeOnly),
    row(Some(Method::POST), PathMatch::Exact(CALL_PATH), Kind::Any),
    row(None, PathMatch::Exact(SCHEMA_PATH), Kind::UpgradeOnly),
    row(Some(Method::POST), PathMatch::Exact(SCHEMA_PATH), Kind::Any),
    row(
        None,
        PathMatch::Template(SERVER_TOOLS_TEMPLATE),
        Kind::UpgradeOnly,
    ),
    row(
        Some(Method::GET),
        PathMatch::Template(SERVER_TOOLS_TEMPLATE),
        Kind::Any,
    ),
    row(
        None,
        PathMatch::Template(PER_TOOL_TEMPLATE),
        Kind::UpgradeOnly,
    ),
    row(
        Some(Method::POST),
        PathMatch::Template(PER_TOOL_TEMPLATE),
        Kind::Any,
    ),
];
