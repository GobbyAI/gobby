//! `GET /api/mcp/templates` on the native mount, dormant.
//!
//! Two claim rows on the gateway surface take the path. A `GET` is bound when the family
//! context holds [`NativeTemplateList`]; nothing in serve installs that extension yet, so
//! every request relays to Python unchanged. A caller a class B cookie confines always
//! relays, as it did before the path was claimed. Any other bound `GET` never reaches
//! Python: with no serve pool, or when the hub fails the listing, it answers Python's 503;
//! a project header Postgres would not read as an id answers Python's generic 500; and the
//! gateway surface refuses one marked as an upgrade, since Python could serve that as a
//! plain `GET`. Ids are read as Postgres reads them. A listing
//! carries only the seven public fields of each parameter, typed, even for a definition the
//! parser refuses, where Python lists the raw params (a named difference: defaults, secret
//! defaults, per-choice values and unknown metadata never leave). A list of key/value pairs
//! is read as Python's `dict()` reads it; any other definition that is no object lists empty
//! public metadata, where Python fails the whole listing (a second named difference). No
//! stored definition sends a bound listing to Python.

use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, Response};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::{Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim};
use serde_json::Value;
use uuid::Uuid;

use crate::front_door::{FrontDoorState, proxy, request_path};
use crate::mcp::confined_lists;

/// `GET /api/mcp/templates`.
pub const TEMPLATES_PATH: &str = "/api/mcp/templates";

/// Binds the native answer. Serve does not install it yet.
pub struct NativeTemplateList;

/// A templates row: after the refusal gate and authentication, from any peer.
const fn row(method: Option<Method>, kind: Kind) -> RouteClaim {
    RouteClaim {
        method,
        path: PathMatch::Exact(TEMPLATES_PATH),
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind,
    }
}

/// The path's upgrade-only row, then its `GET` row.
pub static CLAIMS: &[RouteClaim] = &[
    row(None, Kind::UpgradeOnly),
    row(Some(Method::GET), Kind::Any),
];

/// Whether a request that is not an upgrade is one a templates row claims.
pub(in crate::mcp) fn claims(request: &Request<Body>) -> bool {
    let path = request_path::of(request);
    CLAIMS
        .iter()
        .any(|claim| claim.kind == Kind::Any && claim.matches(request.method(), &path, false))
}

/// Answers one claimed request, or relays it whole.
pub(in crate::mcp) async fn serve(
    state: &FrontDoorState,
    request: Request<Body>,
) -> Response<Body> {
    let bound = request.method() == Method::GET
        && !confined_lists::is_confined(&request)
        && state.context.extension::<NativeTemplateList>().is_some();
    if bound && let Some(pool) = state.context.serve_pool() {
        return answer(&pool, request.uri().query(), request.headers()).await;
    }
    proxy::forward(state, request).await
}

/// The project a request names before any lookup, following Python's precedence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the RED stub constructs no variant; GREEN removes this"
    )
)]
enum Requested {
    /// A project taken as given: the global scope, or the caller's header.
    Given(Uuid),
    /// An explicit `project_id`, which must exist.
    Explicit(Uuid),
    /// No project can be named, or `project_id` is no id Postgres reads: Python's 400.
    Unresolved,
    /// A project header Postgres does not read as an id: Python's generic 500.
    Malformed,
}

/// The request's project before any lookup.
fn requested(query: Option<&str>, headers: &HeaderMap) -> Requested {
    let _ = (query, headers);
    Requested::Unresolved
}

/// The native answer to a bound request. It never relays.
async fn answer(pool: &Pool, query: Option<&str>, headers: &HeaderMap) -> Response<Body> {
    if let Requested::Given(project) | Requested::Explicit(project) = requested(query, headers) {
        let _ = list(pool, project).await;
    }
    Response::new(Body::empty())
}

/// The listing for `project`, or `None` when the hub fails it.
async fn list(pool: &Pool, project: Uuid) -> Option<Vec<Value>> {
    let _ = (pool, project);
    None
}

#[cfg(test)]
#[path = "template_list/tests.rs"]
mod tests;
