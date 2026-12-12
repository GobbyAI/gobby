//! The templates route family: the agent-definition routes of Python's `/api/agents` router
//! (`src/gobby/servers/routes/agents.py`), behind one fail-closed admission gate.
//!
//! The family owns the [`DEFINITIONS`] prefix and claims a request only when its method and
//! decoded path match one of Python's definition routes, so the front door answers a refused
//! admission on those routes and nowhere else. Before any route runs, the gate refuses every
//! caller that is not the operator, as Python's `_require_definition_operator` does
//! (`agents.py:138-144`). A family started over a serve pool answers the read routes
//! ([`crate::definition_reads`]) and the write routes ([`crate::definition_writes`]); every
//! route of a family with no pool answers a typed unavailable, so no claimed request ever
//! reaches Python while the family is Native. A request no definition route matches, including
//! a definition path under another method, goes on to Python unchanged.

use std::net::SocketAddr;
use std::sync::OnceLock;

use axum::Router;
use axum::body::Body;
use axum::http::header::CONTENT_TYPE;
use axum::http::request::Parts;
use axum::http::{HeaderValue, Method, Request, Response, StatusCode};
use axum::routing::any;
use gobby_core::admission::{self, Admission, CallerClass, Refusal};
use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::HookError;
use gobby_core::route_family::{BoxFut, RouteFamily};

use crate::definition_reads::{self, Read, Services};
use crate::definition_writes;

/// The asset tree a family reads its bundled templates from.
pub use gobby_assets::AssetTree;

pub use crate::sync::rule_store::RegexExtractor;

/// The path every definition route sits under, and the family's one prefix.
const DEFINITIONS: &str = "/api/agents/definitions";

/// Every path under [`DEFINITIONS`], for the router. [`route`] has already narrowed a
/// claimed request to Python's templates.
const UNDER_DEFINITIONS: &str = "/api/agents/definitions/{*rest}";

/// Python's refusal of a principal that is not the operator (`agents.py:141-144`).
const NOT_OPERATOR: &str = "Agent API tokens cannot access agent definitions";

/// The code a claimed route answers while the family has no pool to serve it.
const UNWIRED: &str = "definition_route_unavailable";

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
/// login guidance, and every other admitted caller gets Python's 403. The match names every
/// class, so a class added later does not compile until it is placed here. Returns the
/// refusal, or `None` for the operator.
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
        // A renewal is an agent bearer, which Python's `_accepted_bearer` reads as claims or a
        // rejection and never as the operator (auth_service.py:589-594). A runtime grant cannot
        // reach these routes: the front door admits one only on a family's grant requirements
        // (gcore route_family.rs:220-225; gdaemon front_door/admission/grant.rs:299-307), and
        // this family declares none. Python would read the credential presenting the grant, so
        // this arm fails closed rather than mirroring it; revisit it if this family ever binds a
        // grant row.
        CallerClass::AgentRenewal | CallerClass::RuntimeGrant => Some(not_operator()),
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

/// The answer of a route an admitted operator reached and the family cannot serve.
fn unwired() -> Response<Body> {
    Refusal::new(StatusCode::SERVICE_UNAVAILABLE, Some(UNWIRED)).into_response()
}

/// The path parameter at `index` under [`DEFINITIONS`]: a get or export path's definition
/// name and a write path's id at 0, an import path's name at 1.
fn segment(path: &str, index: usize) -> &str {
    path.strip_prefix(DEFINITIONS)
        .and_then(|rest| rest.strip_prefix('/'))
        .and_then(|rest| rest.split('/').nth(index))
        .unwrap_or_default()
}

/// The answer to a claimed definition request: the gate's refusal, or else the route's. A
/// claimed request is never handed on, so it fails closed, and its body is read only after
/// the gate.
async fn answer(services: Option<&Services>, request: Request<Body>) -> Response<Body> {
    let (parts, body) = request.into_parts();
    if let Some(refusal) = refuse(&parts) {
        return refusal;
    }
    let Some(services) = services else {
        return unwired();
    };
    let path = parts.uri.path();
    let query = parts.uri.query();
    let name = segment(path, 0);
    match route(&parts.method, path) {
        Some(Route::List) => definition_reads::serve(services, Read::List, query).await,
        Some(Route::Get) => definition_reads::serve(services, Read::Get(name), query).await,
        Some(Route::Export) => definition_reads::serve(services, Read::Export(name), query).await,
        Some(Route::Create) => definition_writes::create(services, &parts.headers, body).await,
        Some(Route::Update) => {
            definition_writes::update(services, &parts.headers, name, body).await
        }
        Some(Route::Delete) => definition_writes::delete(services, name).await,
        Some(Route::Restore) => definition_writes::restore(services, name).await,
        Some(Route::Import) => definition_writes::import(services, segment(path, 1), query).await,
        Some(Route::Rules) => {
            definition_writes::patch_rules(services, &parts.headers, name, body).await
        }
        Some(Route::RuleSelectors) => {
            definition_writes::patch_rule_selectors(services, &parts.headers, name, body).await
        }
        Some(Route::Variables) => {
            definition_writes::patch_variables(services, &parts.headers, name, body).await
        }
        None => unwired(),
    }
}

/// The templates family. It owns the [`DEFINITIONS`] prefix and claims only Python's
/// definition routes there, and only while it is Native. Its default backend is Proxy.
pub struct TemplatesFamily {
    /// The bundled templates the family reads.
    assets: &'static AssetTree,
    /// Reads the regexes a definition's strings carry, for the write routes' length cap.
    extract: RegexExtractor,
    /// What the start hook built: the read services, or `None` with no serve pool.
    services: OnceLock<Option<Services>>,
}

impl TemplatesFamily {
    /// A family over the embedded bundled templates. The daemon registers one static; a
    /// test may build a fresh family for each door it starts.
    pub const fn new(extract: RegexExtractor) -> Self {
        Self::with_assets(&gobby_assets::BUNDLED, extract)
    }

    /// A family over `assets` in place of the embedded bundled templates.
    pub const fn with_assets(assets: &'static AssetTree, extract: RegexExtractor) -> Self {
        Self {
            assets,
            extract,
            services: OnceLock::new(),
        }
    }

    /// The read services, once the start hook has built them over a serve pool.
    fn services(&self) -> Option<&Services> {
        self.services.get().and_then(Option::as_ref)
    }
}

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for TemplatesFamily {
    fn name(&self) -> &'static str {
        crate::ROUTE_FAMILY
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[DEFINITIONS]
    }

    /// The router serves the services the start hook built. Each family starts once per
    /// process before admission (gcore `family/lifecycle.rs` `start_families`), ahead of the
    /// door's table; a router built before its start stays unwired.
    fn router(&self) -> Router<S> {
        let services = self.services().cloned();
        let serve = move |request: Request<Body>| {
            let services = services.clone();
            async move { answer(services.as_ref(), request).await }
        };
        Router::new()
            .route(DEFINITIONS, any(serve.clone()))
            .route(UNDER_DEFINITIONS, any(serve))
    }

    /// Only Python's definition routes. Every other request under the prefix is Python's,
    /// so a refused admission there is Python's to answer too.
    fn claims(&self, parts: &Parts) -> bool {
        route(&parts.method, parts.uri.path()).is_some()
    }

    /// The same answer as the router's, for a request the family is handed directly. A
    /// request no definition route matches is handed back.
    fn serve_claim<'a>(
        &'a self,
        _state: &'a S,
        _peer: SocketAddr,
        request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        Box::pin(async move {
            if route(request.method(), request.uri().path()).is_none() {
                return Ok(request);
            }
            Err(answer(self.services(), request).await)
        })
    }

    /// Builds the read services over the context's serve pool. The hook runs only for a
    /// Native or Compare entry; a later start keeps the first state.
    fn start<'a>(&'a self, ctx: &'a FamilyContext) -> BoxFut<'a, Result<(), HookError>> {
        Box::pin(async move {
            self.services.get_or_init(|| {
                ctx.serve_pool()
                    .map(|pool| Services::new(pool, self.assets, self.extract))
            });
            Ok(())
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
