//! What a browser caller confined to one project by a class B cookie may read on the two
//! MCP tool lists, `GET /api/mcp/tools` and `GET /api/mcp/{server_name}/tools`.
//!
//! Only the start form with no Python worker owns class B (`serve::browser_testing_for`),
//! so a confined list has no Python answer to relay. It is built natively from the internal
//! registries, which are global, and from the external servers an [`ExternalToolSource`]
//! reports. Every row reaches the answer through the gcore guard ([`admitted`]), which
//! serves the caller's own project's rows and the global rows and nothing else. The front
//! door refuses a foreign project selector before the route runs, and [`GatewayScope`]
//! serves a confined caller GET on the two lists and no other gateway route.

use std::sync::Arc;

use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{Method, Request, Response};
use gobby_core::admission::{
    Admission, BrowserScope, Caller, ObjectScope, Refusal, Scoped, scoped_list,
};
use gobby_core::route_family::{BoxFut, Kind, PathMatch};
use serde_json::Value;

use super::rest::{REST_CLAIMS, SERVER_TOOLS_TEMPLATE, TOOLS_PATH};
use crate::front_door::FrontDoorState;

/// The object kind the two lists address, for [`ObjectScope::Object`].
const OBJECT_KIND: &str = "mcp_server";

/// One MCP server row a confined list may serve.
#[derive(Clone, Debug, PartialEq)]
pub struct ExternalServer {
    /// The server name.
    pub name: String,
    /// The project the row belongs to, or `None` for a global row. A source that reads
    /// rows stored under Python's global project id reports them as `None`, since the
    /// guard serves only `None` as global.
    pub project_id: Option<String>,
    /// Whether the row is enabled.
    pub enabled: bool,
    /// The server's tools, each a JSON object in the list's tool shape.
    pub tools: Vec<Value>,
}

/// Where the external servers' rows come from. GW-2 never reads the server table; the
/// chunk that owns it binds a source. A source returns every project's rows, because the
/// guard filters each row it returns.
pub trait ExternalToolSource: Send + Sync {
    /// Every external server row, of every project.
    fn rows(&self) -> BoxFut<'_, anyhow::Result<Vec<ExternalServer>>>;
}

/// The family context's external source. Its binder builds the source once and inserts
/// this wrapper through `ServeDeps::services` (see `registry_hook`). With no wrapper in
/// the context, a confined list serves the internal rows alone.
#[derive(Clone)]
pub struct ExternalTools(pub Arc<dyn ExternalToolSource>);

/// The rows of `internal` and of `external`'s source that the caller of `parts` may see:
/// for a confined caller, its own project's rows and the global rows, every row of another
/// project dropped. A caller that was not admitted is refused before the source is read,
/// and a failed read answers as the guard answers a failed lookup.
///
/// Only a confined caller is routed here. The rows come back as the guard admitted them,
/// so the list is built from [`Scoped`] values alone.
pub async fn admitted(
    parts: &Parts,
    internal: Vec<ExternalServer>,
    external: Option<&ExternalTools>,
) -> Result<Vec<Scoped<ExternalServer>>, Refusal> {
    scoped_list(parts, |_| async move {
        let mut rows = internal;
        if let Some(ExternalTools(source)) = external {
            rows.extend(source.rows().await?);
        }
        anyhow::Ok(
            rows.into_iter()
                .map(|row| {
                    let project = row.project_id.clone();
                    (row, project)
                })
                .collect(),
        )
    })
    .await
}

/// The gateway's browser scope: GET on the two tool lists, as objects whose project
/// [`admitted`] resolves. Every other gateway route refuses a confined caller, HEAD on the
/// lists and every `/mcp` row included.
pub struct GatewayScope;

impl BrowserScope for GatewayScope {
    fn object_scope(&self, method: &Method, path: &str) -> Option<ObjectScope> {
        (method == Method::GET && is_list(method, path))
            .then_some(ObjectScope::Object { kind: OBJECT_KIND })
    }
}

/// Whether `method` and the decoded `path` are a request the surface claims on one of the
/// two list rows, matched by those rows themselves so the scope never names a request the
/// surface does not claim.
fn is_list(method: &Method, path: &str) -> bool {
    REST_CLAIMS
        .iter()
        .filter(|claim| {
            claim.kind == Kind::Any
                && matches!(
                    claim.path,
                    PathMatch::Exact(TOOLS_PATH) | PathMatch::Template(SERVER_TOOLS_TEMPLATE)
                )
        })
        .any(|claim| claim.matches(method, path, false))
}

/// Whether the request's admitted caller is confined to one project by a class B cookie.
pub(super) fn is_confined<B>(request: &Request<B>) -> bool {
    matches!(
        request.extensions().get::<Admission>(),
        Some(Admission::Admitted(Caller::BrowserConfined(_)))
    )
}

/// Answers a confined caller's list request natively; it never relays, since no Python
/// serves a confined caller. The rows reach the answer only through [`admitted`], and a
/// refusal from the guard is the answer.
pub(super) async fn serve(state: &FrontDoorState, request: Request<Body>) -> Response<Body> {
    let (parts, _body) = request.into_parts();
    let external = state.context.extension::<ExternalTools>();
    let rows = match admitted(&parts, internal_rows(state), external.as_deref()).await {
        Ok(rows) => rows,
        Err(refusal) => return refusal.into_response(),
    };
    answer(state, &parts, rows).await
}

/// The internal registries' servers, each a global row.
fn internal_rows(state: &FrontDoorState) -> Vec<ExternalServer> {
    let Some(runtime) = state.context.extension::<super::runtime::NativeRuntime>() else {
        return Vec::new();
    };
    let Some(tools) = runtime.tools() else {
        return Vec::new();
    };
    let registry = tools.registry();
    registry
        .servers()
        .map(|(server, _)| ExternalServer {
            name: server.to_owned(),
            project_id: None,
            enabled: true,
            tools: registry
                .tools(server)
                .map(super::discovery::entry)
                .collect(),
        })
        .collect()
}

/// The list answer built from the rows the guard admitted.
async fn answer(
    _state: &FrontDoorState,
    _parts: &Parts,
    _rows: Vec<Scoped<ExternalServer>>,
) -> Response<Body> {
    Refusal::not_found().into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_scope_serves_get_on_the_two_lists_and_nothing_else() {
        let served = Some(ObjectScope::Object { kind: OBJECT_KIND });
        let cases = [
            (Method::GET, "/api/mcp/tools", served),
            (Method::GET, "/api/mcp/fixture/tools", served),
            (Method::HEAD, "/api/mcp/tools", None),
            (Method::HEAD, "/api/mcp/fixture/tools", None),
            (Method::GET, "/api/mcp//tools", None),
            (Method::GET, "/api/mcp/a/b/tools", None),
            (Method::GET, "/api/mcp/fixture/tools/measured", None),
            (Method::POST, "/api/mcp/fixture/tools/measured", None),
            (Method::POST, "/api/mcp/tools/call", None),
            (Method::POST, "/api/mcp/tools/schema", None),
            (Method::POST, "/api/mcp/tools/cancel", None),
            (Method::GET, "/mcp", None),
            (Method::POST, "/mcp", None),
            (Method::DELETE, "/mcp", None),
        ];
        let observed: Vec<_> = cases
            .iter()
            .map(|(method, path, _)| {
                (
                    method.clone(),
                    *path,
                    GatewayScope.object_scope(method, path),
                )
            })
            .collect();
        let expected: Vec<_> = cases
            .iter()
            .map(|(method, path, scope)| (method.clone(), *path, *scope))
            .collect();
        assert_eq!(observed, expected);
    }
}
