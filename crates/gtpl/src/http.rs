//! The templates route family: the agent-definition routes of Python's `/api/agents` router
//! (`src/gobby/servers/routes/agents.py`), behind one fail-closed admission gate.
//!
//! The family claims the definition routes by method and path and answers each one itself.
//! Before any route runs, the gate refuses every caller that is not the operator, as Python's
//! `_require_definition_operator` does (`agents.py:138-144`). A route no handler serves yet
//! answers a typed unavailable, so no claimed request ever reaches Python while the family is
//! Native. A request no definition route answers, including a definition path under another
//! method, goes on to Python unchanged.

use std::net::SocketAddr;

use axum::Router;
use axum::body::Body;
use axum::http::header::CONTENT_TYPE;
use axum::http::request::Parts;
use axum::http::{HeaderValue, Method, Request, Response, StatusCode};
use gobby_core::admission::{self, Admission, CallerClass, Refusal};
use gobby_core::route_family::{
    BoxFut, Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim, RouteFamily,
};

/// The path every definition route sits under.
const DEFINITIONS: &str = "/api/agents/definitions";

/// Python's refusal of a principal that is not the operator (`agents.py:141-144`).
const NOT_OPERATOR: &str = "Agent API tokens cannot access agent definitions";

/// The code a claimed route answers while no handler serves it.
const UNWIRED: &str = "definition_route_unavailable";

/// One claim row per method a definition route uses. A row matches every path under
/// [`DEFINITIONS`]; [`route`] narrows it to Python's templates.
const CLAIMS: &[RouteClaim] = &[
    claim(Method::GET),
    claim(Method::POST),
    claim(Method::PUT),
    claim(Method::DELETE),
    claim(Method::PATCH),
];

const fn claim(method: Method) -> RouteClaim {
    RouteClaim {
        method: Some(method),
        path: PathMatch::Segment(DEFINITIONS),
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    }
}

/// The definition routes, in the order Python's router declares them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    /// `GET /definitions` (`agents.py:181`).
    List,
    /// `GET /definitions/{name}/export` (`agents.py:215`).
    Export,
    /// `GET /definitions/{name}` (`agents.py:256`).
    Get,
    /// `POST /definitions` (`agents.py:281`).
    Create,
    /// `PUT /definitions/{definition_id}` (`agents.py:350`).
    Update,
    /// `DELETE /definitions/{definition_id}` (`agents.py:442`).
    Delete,
    /// `POST /definitions/{definition_id}/restore` (`agents.py:458`).
    Restore,
    /// `PATCH /definitions/{definition_id}/rules` (`agents.py:496`).
    Rules,
    /// `PATCH /definitions/{definition_id}/rule-selectors` (`agents.py:533`).
    RuleSelectors,
    /// `PATCH /definitions/{definition_id}/variables` (`agents.py:581`).
    Variables,
    /// `POST /definitions/import/{name}` (`agents.py:836`).
    Import,
}

/// The route Python's router would pick for `method` on the decoded `path`, or `None` when no
/// definition route answers it. A path parameter is one nonempty segment, as Starlette's
/// `{param}` matches; the first declared route wins, so `POST /definitions/import/restore`
/// restores the row `import`.
fn route(method: &Method, path: &str) -> Option<Route> {
    let rest = path.strip_prefix(DEFINITIONS)?;
    let segments: Vec<&str> = match rest {
        "" => Vec::new(),
        rest => rest.strip_prefix('/')?.split('/').collect(),
    };
    if segments.iter().any(|segment| segment.is_empty()) {
        return None;
    }
    let route = match (method.as_str(), segments.as_slice()) {
        ("GET", []) => Route::List,
        ("GET", [_, "export"]) => Route::Export,
        ("GET", [_]) => Route::Get,
        ("POST", []) => Route::Create,
        ("PUT", [_]) => Route::Update,
        ("DELETE", [_]) => Route::Delete,
        ("POST", [_, "restore"]) => Route::Restore,
        ("PATCH", [_, "rules"]) => Route::Rules,
        ("PATCH", [_, "rule-selectors"]) => Route::RuleSelectors,
        ("PATCH", [_, "variables"]) => Route::Variables,
        ("POST", ["import", _]) => Route::Import,
        _ => return None,
    };
    Some(route)
}

/// The gate every definition route runs behind. The operator is an API key, the break-glass
/// credential or a browser session, which Python's `request_principal` reads as `None`. A
/// refusal the front door made is answered as it made it, an unauthenticated caller gets the
/// login guidance, and every other admitted caller gets Python's 403, so a caller class added
/// later is refused until it is placed here. Returns the refusal, or `None` for the operator.
fn refuse(parts: &Parts) -> Option<Response<Body>> {
    let admission = admission::of(parts);
    let class = match admission {
        Admission::Rejected(refusal) => return Some(refusal.clone().into_response()),
        Admission::Unauthenticated => {
            let refusal = Refusal::new(StatusCode::UNAUTHORIZED, Some("missing_auth"));
            return Some(refusal.into_response());
        }
        Admission::Admitted(caller) => caller.class(),
    };
    match class {
        CallerClass::ApiKey | CallerClass::BreakGlass | CallerClass::Browser => None,
        CallerClass::BrowserConfined
        | CallerClass::Agent
        | CallerClass::Internal
        | CallerClass::DaemonOwned => Some(not_operator()),
    }
}

/// Python's 403 body for a principal that is not the operator.
fn not_operator() -> Response<Body> {
    let body = serde_json::json!({ "detail": NOT_OPERATOR }).to_string();
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = StatusCode::FORBIDDEN;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

/// The answer of a route an admitted operator reached and no handler serves yet.
fn unwired(_route: Route) -> Response<Body> {
    Refusal::new(StatusCode::SERVICE_UNAVAILABLE, Some(UNWIRED)).into_response()
}

/// The templates family. It owns no prefix: its claim rows reach it, and only while it is
/// Native. Its default backend is Proxy.
pub struct TemplatesFamily;

/// The one templates family the daemon registers.
pub static TEMPLATES: TemplatesFamily = TemplatesFamily;

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for TemplatesFamily {
    fn name(&self) -> &'static str {
        crate::ROUTE_FAMILY
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> Router<S> {
        Router::new()
    }

    fn route_claims(&self) -> &'static [RouteClaim] {
        CLAIMS
    }

    fn serve_claim<'a>(
        &'a self,
        _state: &'a S,
        _peer: SocketAddr,
        request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        Box::pin(async move {
            let Some(route) = route(request.method(), request.uri().path()) else {
                return Ok(request);
            };
            let (parts, _body) = request.into_parts();
            Err(refuse(&parts).unwrap_or_else(|| unwired(route)))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_follow_python_templates_and_declaration_order() {
        let get = |path: &str| route(&Method::GET, path);
        let post = |path: &str| route(&Method::POST, path);
        assert_eq!(get(DEFINITIONS), Some(Route::List));
        assert_eq!(get("/api/agents/definitions/x/export"), Some(Route::Export));
        assert_eq!(get("/api/agents/definitions/x"), Some(Route::Get));
        assert_eq!(
            post("/api/agents/definitions/import/x"),
            Some(Route::Import)
        );
        assert_eq!(
            post("/api/agents/definitions/import/restore"),
            Some(Route::Restore)
        );
        for path in [
            "/api/agents/definitions/",
            "/api/agents/definitions//export",
            "/api/agents/definitions/x/",
            "/api/agents/definitions/x/y/z",
            "/api/agents/definitionsx",
        ] {
            assert_eq!(get(path), None, "{path}");
        }
        assert_eq!(route(&Method::PATCH, DEFINITIONS), None);
        assert_eq!(route(&Method::HEAD, DEFINITIONS), None);
    }
}
