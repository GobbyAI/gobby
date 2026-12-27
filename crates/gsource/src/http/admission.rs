//! The source-control rows' claims, browser scope and shared admission binding.
//!
//! Python serves five rows (`source_control.py:129-416`): GET status, branches, a branch's
//! commits and diff, and POST branches/checkout. Paths match raw. A branch name may hold
//! slashes, so the commits row is claimed as a GET raw prefix and narrowed here to
//! `branches/<non-empty name>/commits`; any other path under that prefix continues to
//! Python unchanged.

use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{Method, Response, StatusCode};
use gobby_core::admission::{self, Admission, BrowserScope, Caller, ObjectScope, Refusal};
use gobby_core::route_family::{Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim};

pub(super) const STATUS: &str = "/api/source-control/status";
pub(super) const BRANCHES: &str = "/api/source-control/branches";
pub(super) const BRANCH_PREFIX: &str = "/api/source-control/branches/";
pub(super) const COMMITS_SUFFIX: &str = "/commits";
pub(super) const DIFF: &str = "/api/source-control/diff";
pub(super) const CHECKOUT: &str = "/api/source-control/branches/checkout";

const fn claim(method: Method, path: PathMatch) -> RouteClaim {
    RouteClaim {
        method: Some(method),
        path,
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    }
}

/// The five rows, each after the shared refusal and authentication.
pub(crate) const CLAIMS: &[RouteClaim] = &[
    claim(Method::GET, PathMatch::Exact(STATUS)),
    claim(Method::GET, PathMatch::Exact(BRANCHES)),
    claim(Method::GET, PathMatch::RawPrefix(BRANCH_PREFIX)),
    claim(Method::GET, PathMatch::Exact(DIFF)),
    claim(Method::POST, PathMatch::Exact(CHECKOUT)),
];

/// Whether `method` and raw `path` name one of the five rows.
pub(crate) fn is_row(method: &Method, path: &str) -> bool {
    match *method {
        Method::GET => is_read_row(path),
        Method::POST => path == CHECKOUT,
        _ => false,
    }
}

/// `branches/<name>/commits` with a non-empty name, which may hold slashes.
/// A GET row: status, branches, a branch's commits or diff.
pub(crate) fn is_read_row(path: &str) -> bool {
    matches!(path, STATUS | BRANCHES | DIFF) || is_commits(path)
}

fn is_commits(path: &str) -> bool {
    path.strip_prefix(BRANCH_PREFIX)
        .and_then(|rest| rest.strip_suffix(COMMITS_SUFFIX))
        .is_some_and(|name| !name.is_empty())
}

/// Every row, and every GET the raw prefix claims, is scoped by the project selector, so
/// a confined caller keeps reaching Python under the shared selector checks.
pub(crate) struct SourceControlScope;

impl BrowserScope for SourceControlScope {
    fn object_scope(&self, method: &Method, path: &str) -> Option<ObjectScope> {
        let claimed =
            is_row(method, path) || (method == Method::GET && path.starts_with(BRANCH_PREFIX));
        claimed.then_some(ObjectScope::ProjectSelector)
    }
}

/// The shared admission's answer for a claimed request, or `None` when it continues
/// unchanged. A path the rows do not name continues. On a row, a missing or rejected
/// admission answers its refusal, and an admitted caller continues to Python only when
/// Python's source-control routes serve its class. No native effect runs on any path.
pub(crate) fn refusal(parts: &Parts) -> Option<Response<Body>> {
    if !is_row(&parts.method, parts.uri.path()) {
        return None;
    }
    let caller = match admission::of(parts) {
        Admission::Admitted(caller) => caller,
        Admission::Rejected(refusal) => return Some(refusal.clone().into_response()),
        Admission::Unauthenticated => {
            return Some(
                Refusal::new(StatusCode::UNAUTHORIZED, Some("missing_auth")).into_response(),
            );
        }
    };
    match caller {
        Caller::ApiKey { .. } | Caller::BreakGlass | Caller::Browser { .. } => None,
        // The shared selector checks and confined_project narrow the caller's project.
        Caller::BrowserConfined(_) => None,
        // No agent capability names a source-control route (auth_service.py:112).
        Caller::Agent(_) => Some(forbidden()),
        // Produced only on the runtime handshake, and only on routes a family binds a
        // runtime grant to; neither names a source-control row.
        Caller::AgentRenewal(_) => Some(forbidden()),
        Caller::RuntimeGrant(_) => Some(forbidden()),
        // Neither is ever produced from a request.
        Caller::Internal { .. } => Some(forbidden()),
        Caller::DaemonOwned { .. } => Some(forbidden()),
    }
}

fn forbidden() -> Response<Body> {
    Refusal::new(StatusCode::FORBIDDEN, None).into_response()
}
