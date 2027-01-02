//! REST inventory on the native external backend. The passive and schema reads share its cache.

use std::collections::BTreeMap;
use std::time::Duration;

use uuid::Uuid;

use super::*;
use crate::mcp::caller_sessions::HubCallerSessions;
use crate::mcp::compat_client::ContextReply;
use crate::mcp::external::{ExternalBackend, failure_text};
use crate::mcp::registry::{self, ServerRow, inventory, inventory::Snapshot, write::CachedTool};

pub(super) async fn serve(
    state: &FrontDoorState,
    runtime: Option<&NativeRuntime>,
    backend: &ExternalBackend,
    request: Request<Body>,
) -> Response<Body> {
    let Some(pool) = state.context.serve_pool() else {
        return state.backend_unavailable();
    };
    let path = request_path::of(&request).into_owned();
    let (parts, body) = request.into_parts();
    let values = if path == SCHEMA_PATH {
        match read_capped_to(body, REQUEST_MAX_BYTES).await {
            Read::Whole { bytes, .. } => match serde_json::from_slice::<Value>(&bytes) {
                Ok(values) => values,
                Err(error) => return invalid_json(&error),
            },
            Read::TooLarge => return rest_shapes::body_too_large(),
            Read::Broken(_) => {
                return rest_shapes::refused(
                    StatusCode::BAD_REQUEST,
                    "Invalid JSON: Expecting value",
                );
            }
        }
    } else {
        Value::Null
    };
    let schema = if path == SCHEMA_PATH {
        match SchemaRef::from_body(&values) {
            Ok(schema) => Some(schema),
            Err(response) => return *response,
        }
    } else {
        None
    };
    if path != TOOLS_PATH
        && let Some(response) = caller_context::break_glass_wrapper_refusal(&parts)
    {
        return response;
    }
    let Admission::Admitted(caller) = admission::of(&parts) else {
        return Refusal::new(StatusCode::UNAUTHORIZED, None).into_response();
    };
    let wrapper = wrapper_version(&parts).ok().flatten().is_some();
    let context = match request_context(state, &pool, &parts, caller, &values, wrapper).await {
        Ok(context) => context,
        Err(NoContext::Refused(response) | NoContext::Unavailable(response)) => return *response,
    };
    let Some(project) = context
        .project_id
        .as_deref()
        .and_then(|id| Uuid::try_parse(id).ok())
    else {
        return rest_shapes::internal_error();
    };
    let tools = runtime.and_then(NativeRuntime::tools).map(Arc::as_ref);
    let worker = backend.worker_inventory();
    if worker.is_none() && backend.requires_worker_inventory() {
        return state.backend_unavailable();
    }
    let inventory = RequestInventory {
        state,
        pool: &pool,
        backend,
        project,
        tools,
        worker: worker.as_deref(),
        session: preflight::pass_runs(Served::RestCall, wrapper, caller)
            .then_some(context.session_id.as_deref())
            .flatten(),
        oauth_operator: matches!(caller, Caller::ApiKey { .. } | Caller::Browser { .. }),
    };
    let result = if let Some(schema) = schema {
        inventory.schema(schema).await
    } else if path == TOOLS_PATH {
        inventory.list(&parts).await
    } else {
        let Some(server) = listed_server(&parts, &path).flatten() else {
            return Refusal::not_found().into_response();
        };
        inventory.server(&server).await
    };
    match result {
        Ok(response) => response,
        Err(error) => failed(failure_text(&error).as_ref()),
    }
}

async fn request_context(
    state: &FrontDoorState,
    pool: &Arc<Pool>,
    parts: &Parts,
    caller: &Caller,
    body: &Value,
    wrapper: bool,
) -> Result<ContextReply, NoContext> {
    let mut context = if matches!(caller, Caller::BreakGlass) {
        ContextReply {
            session_id: None,
            project_id: registry::template_list::project_header(&parts.headers),
            dispatch_project_id: None,
            server_resolution: None,
        }
    } else {
        let authority = EffectAuthority::from_verified(parts, pool)
            .await
            .map_err(|_| {
                NoContext::Refused(Box::new(
                    Refusal::new(StatusCode::FORBIDDEN, None).into_response(),
                ))
            })?;
        if let Caller::Agent(claims) = caller {
            return resolve_agent_context(state, pool, claims, parts, body, wrapper).await;
        }
        resolve_operator_context(
            state,
            &HubCallerSessions::new(pool.clone()),
            authority.class(),
            parts,
            wrapper,
            None,
        )
        .await?
    };
    context.project_id = Some(settle_operator_project(pool, parts, body, &mut context).await?);
    Ok(context)
}

struct RequestInventory<'a> {
    state: &'a FrontDoorState,
    pool: &'a Pool,
    backend: &'a ExternalBackend,
    project: Uuid,
    tools: Option<&'a NativeTools>,
    worker: Option<&'a crate::lifecycle::worker_ops::McpInventory>,
    session: Option<&'a str>,
    oauth_operator: bool,
}

impl RequestInventory<'_> {
    fn internal(&self, name: &str) -> Option<Vec<Value>> {
        let name = self.tools.map_or(name, |tools| tools.internal_alias(name));
        let worker = self.worker.and_then(|inventory| inventory.get(name));
        let native = self
            .tools
            .filter(|tools| tools.registry().servers().any(|(server, _)| server == name));
        if worker.is_none() && native.is_none() {
            return None;
        }
        let mut entries: serde_json::Map<String, Value> = worker
            .into_iter()
            .flatten()
            .map(|(name, tool)| (name.clone(), json!({"name": name, "brief": tool["brief"]})))
            .collect();
        if let Some(native) = native {
            for tool in native.registry().tools(name) {
                if !entries.contains_key(tool.name())
                    || matches!(
                        native.table().dispatch(name, tool.name()),
                        crate::mcp::routing::Dispatch::Native(_)
                    )
                {
                    entries.insert(tool.name().into(), crate::mcp::discovery::entry(tool));
                }
            }
        }
        Some(entries.into_values().collect())
    }

    async fn refreshed(&self, row: &ServerRow, project: Uuid) -> anyhow::Result<Snapshot> {
        let seconds = tool_timeout(self.pool).await;
        let connect = row
            .connect_timeout
            .filter(|seconds| seconds.is_finite() && *seconds > 0.0);
        let budget = Duration::try_from_secs_f64(seconds + connect.unwrap_or(seconds))?;
        let offered = self
            .backend
            .refresh_inventory_as(project, row, budget, self.oauth_operator)
            .await?;
        let mut snapshot = inventory::cached(self.pool, row)
            .await?
            .ok_or_else(|| anyhow::anyhow!("MCP server changed during inventory discovery"))?;
        let order: BTreeMap<_, _> = offered
            .iter()
            .enumerate()
            .map(|(index, tool)| (tool.name.trim(), index))
            .collect();
        snapshot
            .tools
            .sort_by_key(|tool| order.get(tool.name.as_str()).copied().unwrap_or(usize::MAX));
        Ok(snapshot)
    }

    async fn list(&self, parts: &Parts) -> anyhow::Result<Response<Body>> {
        let include_metrics = match query_param(parts, "include_metrics").as_deref() {
            Some(flag) => match confined_lists::parse_metrics_flag(flag) {
                Ok(flag) => flag,
                Err(body) => {
                    return Ok(rest_shapes::answer(StatusCode::UNPROCESSABLE_ENTITY, &body));
                }
            },
            None => false,
        };
        let filter = query_param(parts, "server_filter").filter(|filter| !filter.is_empty());
        let mut listed = match filter {
            Some(name) => self.filtered(&name).await?,
            None => self.passive().await?,
        };
        if include_metrics {
            confined_lists::enrich_metrics(self.state, &self.project.to_string(), &mut listed)
                .await?;
        }
        Ok(rest_shapes::ok(&json!({"success": true, "tools": listed})))
    }

    async fn passive(&self) -> anyhow::Result<BTreeMap<String, Vec<Value>>> {
        let mut external = inventory::brief_rows(self.pool, Some(self.project)).await?;
        external.sort_by_key(|row| row.project_id.is_some());
        let mut listed: BTreeMap<_, _> = external
            .into_iter()
            .filter(|row| row.enabled)
            .map(|row| (row.name, row.tools))
            .collect();
        let native = self
            .tools
            .into_iter()
            .flat_map(|tools| tools.registry().servers())
            .map(|(name, _)| name);
        let worker = self
            .worker
            .into_iter()
            .flat_map(|inventory| inventory.keys())
            .map(String::as_str);
        listed.extend(
            native
                .chain(worker)
                .filter_map(|name| self.internal(name).map(|tools| (name.to_owned(), tools))),
        );
        Ok(listed)
    }

    async fn filtered(&self, name: &str) -> anyhow::Result<BTreeMap<String, Vec<Value>>> {
        if let Some(internal) = self.internal(name) {
            return Ok(BTreeMap::from([(name.into(), internal)]));
        }
        let Some(row) = registry::resolve(self.pool, self.project, name).await? else {
            return Ok(BTreeMap::new());
        };
        let entries = if row.enabled {
            match self.refreshed(&row, self.project).await {
                Ok(snapshot) => snapshot
                    .tools
                    .iter()
                    .map(|tool| inventory::brief(&tool.name, tool.description.as_deref()))
                    .collect(),
                Err(error) => {
                    tracing::warn!(error = %failure_text(&error), "Could not list external MCP tools");
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };
        Ok(BTreeMap::from([(row.name, entries)]))
    }

    async fn server(&self, name: &str) -> anyhow::Result<Response<Body>> {
        let (name, tools) = if let Some(tools) = self.internal(name) {
            (name.to_owned(), tools)
        } else if let Some(row) = registry::resolve(self.pool, self.project, name).await? {
            match self.refreshed(&row, self.project).await {
                Ok(snapshot) => (
                    row.name,
                    snapshot.tools.into_iter().map(full_tool).collect(),
                ),
                Err(error) => {
                    return Ok(failed(&format!(
                        "Failed to list tools: {}",
                        failure_text(&error)
                    )));
                }
            }
        } else {
            return Ok(rest_shapes::refused(
                StatusCode::NOT_FOUND,
                &format!("Unknown MCP server: '{name}'"),
            ));
        };
        if let (Some(session), Some(leases)) =
            (self.session, self.tools.and_then(NativeTools::leases))
        {
            leases.observe_server(session, &name).await;
        }
        Ok(rest_shapes::ok(
            &json!({"success": true, "tools": tools, "tool_count": tools.len()}),
        ))
    }

    async fn schema(&self, reference: SchemaRef<'_>) -> anyhow::Result<Response<Body>> {
        let SchemaRef { server, id, tool } = reference;
        let proxy_namespace = server == "gobby" && id.is_none();
        let target = self
            .tools
            .map_or(server, |tools| tools.internal_alias(server));
        let worker = id.is_none().then_some(self.worker).flatten();
        let worker_tool = if proxy_namespace {
            worker.and_then(|inventory| inventory.values().find_map(|tools| tools.get(tool)))
        } else {
            worker.and_then(|inventory| inventory.get(target)?.get(tool))
        };
        if let Some(registry) = self
            .tools
            .filter(|_| id.is_none())
            .map(NativeTools::registry)
        {
            let known = if proxy_namespace {
                registry.servers().find_map(|(name, _)| {
                    registry
                        .tool(name, tool)
                        .map(|registered| (name, registered))
                })
            } else {
                registry
                    .tool(target, tool)
                    .map(|registered| (target, registered))
            };
            if let Some((name, known)) = known
                && (worker_tool.is_none()
                    || self.tools.is_some_and(|tools| {
                        matches!(
                            tools.table().dispatch(name, tool),
                            crate::mcp::routing::Dispatch::Native(_)
                        )
                    }))
            {
                return Ok(self
                    .leased_schema(server, tool, rest_shapes::described(known, server))
                    .await);
            }
        }
        if let Some(worker_tool) = worker_tool {
            let mut schema = worker_tool.clone();
            if let Some(fields) = schema.as_object_mut() {
                fields.remove("brief");
                fields.insert("success".into(), Value::Bool(true));
                fields.insert("server".into(), Value::String(server.to_owned()));
            }
            return Ok(self.leased_schema(server, tool, schema).await);
        }
        if id.is_none() && self.internal(server).is_some() {
            return Ok(rest_shapes::refused(
                StatusCode::NOT_FOUND,
                &format!("Tool '{tool}' not found on server '{server}'"),
            ));
        }
        let row = if let Some(id) = id {
            match Uuid::try_parse(id) {
                Ok(id) => registry::get_by_id(self.pool, self.project, id).await?,
                Err(_) => None,
            }
        } else if proxy_namespace {
            let matched = self
                .passive()
                .await?
                .into_iter()
                .find_map(|(server, tools)| {
                    tools
                        .iter()
                        .any(|entry| entry.get("name").and_then(Value::as_str) == Some(tool))
                        .then_some(server)
                });
            let Some(matched) = matched else {
                return Ok(failed(&format!(
                    "Tool '{tool}' not found on any server (server_name='gobby' is not a real server — use list_mcp_servers() to discover server names)"
                )));
            };
            registry::resolve(self.pool, self.project, &matched).await?
        } else {
            registry::resolve(self.pool, self.project, server).await?
        };
        let Some(row) = row else {
            return Ok(rest_shapes::unknown_server_reply(id.unwrap_or(server)));
        };
        let project = if id.is_some() {
            row.project_id
        } else {
            self.project
        };
        let cached = match inventory::cached(self.pool, &row).await? {
            Some(cached)
                if cached.populated
                    || self
                        .backend
                        .empty_inventory_current(row.id, &cached.revision) =>
            {
                cached
            }
            _ => match self.refreshed(&row, project).await {
                Ok(snapshot) => {
                    if !snapshot.populated {
                        self.backend
                            .remember_empty_inventory(row.id, snapshot.revision.clone());
                    }
                    snapshot
                }
                Err(error) => {
                    return Ok(schema_failed(
                        &row.name,
                        tool,
                        failure_text(&error).as_ref(),
                    ));
                }
            },
        };
        let Some(known) = cached.tools.into_iter().find(|known| known.name == tool) else {
            return Ok(schema_failed(
                &row.name,
                tool,
                &format!("Tool {tool} not found on server {}", row.name),
            ));
        };
        let server = if proxy_namespace { server } else { &row.name };
        let mut schema = json!({"success": true, "server": server, "name": known.name,
            "inputSchema": known.input_schema});
        if let Some(description) = known.description.filter(|text| !text.is_empty()) {
            schema["description"] = Value::String(description);
        }
        Ok(self.leased_schema(server, tool, schema).await)
    }

    async fn leased_schema(&self, server: &str, tool: &str, body: Value) -> Response<Body> {
        if let (Some(session), Some(leases)) =
            (self.session, self.tools.and_then(NativeTools::leases))
        {
            leases.record(session, server, tool).await;
        }
        rest_shapes::ok(&body)
    }
}

struct SchemaRef<'a> {
    server: &'a str,
    id: Option<&'a str>,
    tool: &'a str,
}

impl<'a> SchemaRef<'a> {
    fn from_body(body: &'a Value) -> Result<Self, Box<Response<Body>>> {
        let field = |name| {
            body.get(name)
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
        };
        let server = field("server_name");
        let id = field("server_id");
        match (server, id, field("tool_name")) {
            (Some(server), id, Some(tool)) => {
                let (server, tool) = rest_shapes::schema_ref(server, tool);
                Ok(Self { server, id, tool })
            }
            (None, Some(id), Some(tool)) => Ok(Self {
                server: "",
                id: Some(id),
                tool,
            }),
            _ => Err(Box::new(rest_shapes::refused(
                StatusCode::BAD_REQUEST,
                "Required fields: server_name or server_id, and tool_name",
            ))),
        }
    }
}

fn full_tool(tool: CachedTool) -> Value {
    json!({"name": tool.name, "description": tool.description.unwrap_or_default(),
        "inputSchema": tool.input_schema.unwrap_or_else(|| json!({}))})
}

fn schema_failed(server: &str, tool: &str, error: &str) -> Response<Body> {
    failed(&format!(
        "Failed to get schema for {tool} on {server}: {error}"
    ))
}

fn failed(error: &str) -> Response<Body> {
    rest_shapes::ok(&json!({"success": false, "error": error}))
}

fn invalid_json(error: &serde_json::Error) -> Response<Body> {
    let message = error.to_string();
    let detail = if message.starts_with("key must be a string") {
        "Expecting property name enclosed in double quotes"
    } else if message.starts_with("trailing characters") {
        "Extra data"
    } else {
        "Expecting value"
    };
    rest_shapes::refused(StatusCode::BAD_REQUEST, &format!("Invalid JSON: {detail}"))
}
