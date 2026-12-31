//! What a browser caller confined to one project by a class B cookie may read on the two
//! MCP tool lists, `GET /api/mcp/tools` and `GET /api/mcp/{server_name}/tools`.
//!
//! Only the start form with no Python worker owns class B (`serve::browser_testing_for`),
//! so a confined list has no Python answer to relay. It is built natively from the internal
//! registries, which are global, and from the external servers an [`ExternalToolSource`]
//! reports. Every row reaches the answer through the gcore guard ([`admitted`]), which
//! serves the caller's own project's rows and the global rows and nothing else. The front
//! door refuses a foreign project selector before the route runs, and [`GatewayScope`]
//! serves a confined caller GET on the two lists and on the template list, which relays to
//! Python, and no other gateway route.

use std::collections::{BTreeMap, HashMap, btree_map::Entry};
use std::sync::Arc;

use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{Method, Request, Response, StatusCode};
use gobby_core::admission::{
    self, Admission, BrowserScope, Caller, ObjectScope, Refusal, Scoped, scoped_list,
};
use gobby_core::route_family::{BoxFut, Kind, PathMatch};
use serde_json::{Value, json};

use super::registry::template_list::TEMPLATES_PATH;
use super::rest::{REST_CLAIMS, SERVER_TOOLS_TEMPLATE, TOOLS_PATH};
use super::rest_shapes;
use super::runtime::NativeRuntime;
use crate::front_door::FrontDoorState;
use crate::front_door::request_path::DecodedPath;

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
/// [`admitted`] resolves, and GET on the template list, whose project selector the front
/// door checks before the request relays to Python. Every other gateway route refuses a
/// confined caller, HEAD on the lists and every `/mcp` row included.
pub struct GatewayScope;

impl BrowserScope for GatewayScope {
    fn object_scope(&self, method: &Method, path: &str) -> Option<ObjectScope> {
        if method != Method::GET {
            return None;
        }
        if path == TEMPLATES_PATH {
            return Some(ObjectScope::ProjectSelector);
        }
        is_list(method, path).then_some(ObjectScope::Object { kind: OBJECT_KIND })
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
    let registry_source = state.context.serve_pool().and_then(|pool| {
        state
            .context
            .extension::<super::external::ExternalBackend>()?;
        Some(ExternalTools(Arc::new(
            super::registry::inventory::RegistryTools(pool),
        )))
    });
    let rows = match admitted(
        &parts,
        internal_rows(state),
        external.as_deref().or(registry_source.as_ref()),
    )
    .await
    {
        Ok(rows) => rows,
        Err(refusal) => return refusal.into_response(),
    };
    answer(state, &parts, rows).await
}

/// The internal registries' servers, each a global row.
fn internal_rows(state: &FrontDoorState) -> Vec<ExternalServer> {
    let Some(runtime) = state.context.extension::<NativeRuntime>() else {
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
    state: &FrontDoorState,
    parts: &Parts,
    rows: Vec<Scoped<ExternalServer>>,
) -> Response<Body> {
    let path = DecodedPath::decode(parts.uri.path());
    let query: HashMap<_, _> =
        form_urlencoded::parse(parts.uri.query().unwrap_or_default().as_bytes()).collect();
    let global_only = query.get("scope").is_some_and(|scope| scope == "global");
    if path.as_str() != TOOLS_PATH {
        let Some(server) = path.as_str().split('/').nth(3) else {
            return Refusal::not_found().into_response();
        };
        let mut selected = select_rows(rows, Some(server), global_only);
        let Some(tools) = selected.remove(server) else {
            return rest_shapes::refused(
                StatusCode::NOT_FOUND,
                &format!("Server '{server}' not found"),
            );
        };
        return rest_shapes::ok(
            &json!({"success": true, "tool_count": tools.len(), "tools": tools}),
        );
    }

    let include_metrics = match query
        .get("include_metrics")
        .map(|flag| parse_metrics_flag(flag))
    {
        Some(Ok(flag)) => flag,
        Some(Err(body)) => return rest_shapes::answer(StatusCode::UNPROCESSABLE_ENTITY, &body),
        None => false,
    };
    let filter = query
        .get("server_filter")
        .map(|name| name.as_ref())
        .filter(|name| !name.is_empty());
    let mut listed = select_rows(rows, filter, global_only);
    if include_metrics {
        let Admission::Admitted(Caller::BrowserConfined(scope)) = admission::of(parts) else {
            return Refusal::not_found().into_response();
        };
        if enrich_metrics(state, &scope.project_id, &mut listed)
            .await
            .is_err()
        {
            tracing::warn!("Could not load confined MCP list metrics");
            return rest_shapes::internal_error();
        }
    }
    rest_shapes::ok(&json!({"success": true, "tools": listed}))
}

fn select_rows(
    rows: Vec<Scoped<ExternalServer>>,
    server: Option<&str>,
    global_only: bool,
) -> BTreeMap<String, Vec<Value>> {
    let mut selected: BTreeMap<String, ExternalServer> = BTreeMap::new();
    for row in rows.into_iter().map(Scoped::into_inner) {
        if (global_only && row.project_id.is_some())
            || server.is_some_and(|server| row.name != server)
            || (server.is_none() && !row.enabled)
        {
            continue;
        }
        match selected.entry(row.name.clone()) {
            Entry::Vacant(entry) => {
                entry.insert(row);
            }
            Entry::Occupied(mut entry)
                if entry.get().project_id.is_none() && row.project_id.is_some() =>
            {
                entry.insert(row);
            }
            Entry::Occupied(_) => {}
        }
    }
    selected
        .into_iter()
        .map(|(name, row)| (name, if row.enabled { row.tools } else { Vec::new() }))
        .collect()
}

pub(super) fn parse_metrics_flag(input: &str) -> Result<bool, Value> {
    match input.to_ascii_lowercase().as_str() {
        "1" | "on" | "t" | "true" | "y" | "yes" => Ok(true),
        "0" | "off" | "f" | "false" | "n" | "no" => Ok(false),
        _ => Err(json!({"detail": [{
            "type": "bool_parsing",
            "loc": ["query", "include_metrics"],
            "msg": "Input should be a valid boolean, unable to interpret input",
            "input": input,
        }]})),
    }
}

#[derive(Default)]
struct ToolMetrics {
    call_count: i32,
    success_rate: Option<f64>,
    avg_latency_ms: Option<f32>,
}

pub(super) async fn enrich_metrics(
    state: &FrontDoorState,
    project: &str,
    listed: &mut BTreeMap<String, Vec<Value>>,
) -> anyhow::Result<()> {
    let servers: Vec<&str> = listed
        .iter()
        .filter(|(_, tools)| !tools.is_empty())
        .map(|(name, _)| name.as_str())
        .collect();
    if servers.is_empty() {
        return Ok(());
    }

    let mut metrics = HashMap::<String, HashMap<String, ToolMetrics>>::new();
    let runtime = state.context.extension::<NativeRuntime>();
    if let Some(pool) = runtime
        .as_deref()
        .and_then(|runtime| runtime.metrics_pool.as_deref())
    {
        let client = pool.get().await?;
        let rows = client
            .query(
                "SELECT server_name, tool_name, call_count,
                    CASE WHEN call_count > 0 THEN success_count::double precision / call_count END,
                    avg_latency_ms
               FROM tool_metrics
              WHERE project_id = $1::text::uuid AND server_name = ANY($2)",
                &[&project, &servers],
            )
            .await?;
        for row in rows {
            metrics.entry(row.try_get(0)?).or_default().insert(
                row.try_get(1)?,
                ToolMetrics {
                    call_count: row.try_get(2)?,
                    success_rate: row.try_get(3)?,
                    avg_latency_ms: row.try_get(4)?,
                },
            );
        }
    }

    let missing = ToolMetrics::default();
    for (server, tools) in listed {
        let server_metrics = metrics.get(server);
        for tool in tools.iter_mut().filter_map(Value::as_object_mut) {
            let Some(name) = tool.get("name").and_then(Value::as_str) else {
                continue;
            };
            let values = server_metrics
                .and_then(|metrics| metrics.get(name))
                .unwrap_or(&missing);
            tool.insert("call_count".into(), json!(values.call_count));
            tool.insert("success_rate".into(), json!(values.success_rate));
            tool.insert("avg_latency_ms".into(), json!(values.avg_latency_ms));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_scope_serves_get_on_the_two_lists_and_the_template_list_and_nothing_else() {
        let served = Some(ObjectScope::Object { kind: OBJECT_KIND });
        let selected = Some(ObjectScope::ProjectSelector);
        let cases = [
            (Method::GET, "/api/mcp/tools", served),
            (Method::GET, "/api/mcp/fixture/tools", served),
            (Method::GET, "/api/mcp/templates", selected),
            (Method::HEAD, "/api/mcp/templates", None),
            (Method::POST, "/api/mcp/templates", None),
            (Method::GET, "/api/mcp/templates/", None),
            (Method::GET, "/api/mcp/templates/fixture", None),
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
