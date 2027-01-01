use anyhow::{Context, Result};
use axum::body::Body;
use axum::http::Response;
use gobby_core::admission::json_decode_error;
use gobby_core::mcp_canonical::coerce_string_arguments;
use gobby_core::postgres_pool::Pool;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::mcp::argument_check::refusal_with_message;
use crate::mcp::compat_client::CallReq;
use crate::mcp::intercept::NativeTools;
use crate::mcp::py_text::writes_an_integer_held_as_float;
use crate::mcp::request_budget::tag_reply;
use crate::mcp::rest_shapes::unknown_server_reply;
use crate::mcp::routing::{Backend, BackendTable};
use crate::mcp::{registry, resolve};

use super::{CallContext, FrontDoorState, Outcome, Ready, Scope, cancelled, tombstoned};

pub(super) struct RestCall {
    pub(super) server: String,
    /// The server name passed to tool routing before aliases or policy rewrites.
    pub(super) caller_server: String,
    pub(super) server_id: Option<String>,
    pub(super) tool: String,
    pub(super) arguments: Map<String, Value>,
    pub(super) offload: bool,
    pub(super) intent: Option<String>,
    /// These inputs were previously relayed whole. Proxy and Compare still read them there.
    pub(super) native_only: bool,
    pub(super) shape_refusal: Option<ShapeRefusal>,
}

impl RestCall {
    /// Per-tool routes use public aliases. The wrapper route classifies the selected name.
    pub(super) fn backend(&self, table: &BackendTable, per_tool: bool) -> Backend {
        if per_tool {
            table.resolved_backend(&self.server, &self.tool)
        } else {
            table.backend(&self.server, &self.tool)
        }
    }

    pub(super) fn native_wrapper_candidate(&self, tools: &NativeTools) -> bool {
        self.backend(tools.table(), false) == Backend::Native
            || tools.external_for(&self.server).is_some()
            || (self.server_id.is_some() && tools.external().is_some())
    }

    pub(super) fn outbound(
        &self,
        body: &Value,
        cli_internal: bool,
        timeout: Option<f64>,
    ) -> String {
        let request = CallReq {
            surface: "rest".to_owned(),
            server_name: self.server.clone(),
            tool_name: self.tool.clone(),
            arguments: Value::Object(self.arguments.clone()),
            body: Some(body.clone()),
            session_id: None,
            project_id: None,
            decided: None,
            prepared: None,
            timeout,
            cli_internal,
        };
        serde_json::to_string(&request).unwrap_or_default()
    }

    /// An explicit ID must never match a UUID-shaped name, or a row in another project.
    /// The call dispatches the resulting name with Python's project-over-global precedence.
    pub(super) async fn resolve_id(&mut self, pool: &Pool, project: Option<&str>) -> Result<bool> {
        let Some(raw) = self.server_id.as_deref() else {
            return Ok(true);
        };
        let Ok(id) = Uuid::parse_str(raw) else {
            return Ok(false);
        };
        if id.to_string() != raw {
            return Ok(false);
        }
        let Some(row) = registry::get_by_id(pool, project_uuid(project)?, id).await? else {
            return Ok(false);
        };
        self.caller_server.clone_from(&row.name);
        self.server = row.name;
        Ok(true)
    }

    /// The REST route checks its visible server scope before dispatch checks its own scope.
    pub(super) async fn route_scope_refusal(
        &self,
        state: &FrontDoorState,
        ready: &Ready<'_>,
        context: &CallContext,
        scope: Option<&Scope>,
        call_id: Option<&str>,
        external_call_route: bool,
    ) -> Option<Outcome> {
        if !external_call_route || self.server_id.is_some() {
            return None;
        }
        let Ok(project) = project_uuid(context.project_id.as_deref()) else {
            return Some(Outcome::ContextUnavailable(state.backend_unavailable()));
        };
        let resolved = resolve::resolve_external(ready.pool, project, &self.server).await;
        if tombstoned(ready.cancel, scope, call_id) {
            return Some(cancelled(&self.server, &self.tool));
        }
        match resolved {
            Ok(Some(_)) => None,
            Ok(None) => Some(Outcome::Answer(unknown_server_reply(&self.server))),
            Err(_) => Some(Outcome::ContextUnavailable(state.backend_unavailable())),
        }
    }

    /// Resolve argument guidance through the registry or a scoped cache read only.
    pub(super) async fn shape_answer(
        &self,
        refusal: ShapeRefusal,
        tools: &NativeTools,
        pool: &Pool,
        project: Option<&str>,
        external: bool,
    ) -> Result<Response<Body>> {
        if external {
            let project = project_uuid(project)?;
            let Some(row) = resolve::resolve_external(pool, project, &self.server).await? else {
                return Ok(unknown_server_reply(&self.server));
            };
            // Guidance is optional. An unavailable cache cannot hide the argument error.
            let schema =
                registry::cached_input_schema(pool, project, row.id, &row.name, &self.tool)
                    .await
                    .ok()
                    .flatten();
            return Ok(refusal.answer(&row.name, &self.tool, schema.as_ref()));
        }
        let schema = tools
            .registry()
            .tool(&self.server, &self.tool)
            .map(|tool| tool.input_schema());
        Ok(refusal.answer(&self.server, &self.tool, schema))
    }
}

/// Python's truth value of a JSON value.
pub(super) fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(entries) => !entries.is_empty(),
    }
}

/// `None` leaves ingress types without a faithful native representation to Python.
pub(super) fn read_call(body: &Map<String, Value>) -> Result<Option<RestCall>, &'static str> {
    let offload = match body.get("offload") {
        None => true,
        Some(Value::Bool(offload)) => *offload,
        Some(_) => return Err("offload must be a boolean"),
    };
    let field = |name: &str| body.get(name).filter(|value| truthy(value));
    let (server, server_id, tool) = (field("server_name"), field("server_id"), field("tool_name"));
    if (server.is_none() && server_id.is_none()) || tool.is_none() {
        return Err("Required fields: server_name or server_id, and tool_name");
    }
    if server_id.is_some_and(|value| !value.is_string())
        || (server_id.is_none() && server.is_some_and(|value| !value.is_string()))
    {
        return Ok(None);
    }
    let Some(Value::String(tool)) = tool else {
        return Ok(None);
    };
    let server_id = server_id.and_then(Value::as_str).map(str::to_owned);
    let caller_server = server.and_then(Value::as_str);
    let server = caller_server
        .or(server_id.as_deref())
        .unwrap_or_default()
        .to_owned();
    let raw = body.get("arguments");
    let Some((arguments, shape_refusal)) = prepare_arguments(raw) else {
        return Ok(None);
    };
    let intent = match body.get("intent") {
        Some(Value::String(intent)) if !intent.is_empty() => Some(intent.clone()),
        _ => None,
    };
    Ok(Some(RestCall {
        caller_server: caller_server.unwrap_or_default().to_owned(),
        server,
        native_only: server_id.is_some() || raw.is_some_and(|value| !value.is_object()),
        server_id,
        tool: tool.clone(),
        arguments,
        offload,
        intent,
        shape_refusal,
    }))
}

#[derive(Clone, Copy)]
pub(super) enum ShapeRefusal {
    InvalidJson,
    NonObjectJson(&'static str),
    NonObject(&'static str),
}

impl ShapeRefusal {
    fn answer(self, server: &str, tool: &str, schema: Option<&Value>) -> Response<Body> {
        let kind = match self {
            Self::InvalidJson => "string that isn't valid JSON",
            Self::NonObjectJson(kind) | Self::NonObject(kind) => kind,
        };
        let message = format!("Invalid arguments: expected dict, got {kind}");
        tag_reply(&refusal_with_message(
            server,
            tool,
            message.clone(),
            vec![message],
            schema,
        ))
    }
}

fn prepare_arguments(raw: Option<&Value>) -> Option<(Map<String, Value>, Option<ShapeRefusal>)> {
    let Some(raw) = raw.filter(|value| truthy(value)) else {
        return Some((Map::new(), None));
    };
    let refusal = match raw {
        Value::Object(arguments) => return Some((arguments.clone(), None)),
        Value::String(text) => {
            match coerce_string_arguments(text, read_argument_object) {
                Some(ArgumentObject::Native(arguments)) => {
                    return Some((arguments, None));
                }
                Some(ArgumentObject::Relay) => return None,
                None => {}
            }
            if json_decode_error(text).is_some() {
                ShapeRefusal::InvalidJson
            } else {
                let token = text.trim_matches([' ', '\t', '\r', '\n']);
                let kind = match token.as_bytes().first().copied() {
                    Some(b'[') => "list",
                    Some(b'"') => "str",
                    Some(b'n') => "NoneType",
                    Some(b't' | b'f') => "bool",
                    _ if matches!(token, "NaN" | "Infinity" | "-Infinity")
                        || token.contains(['.', 'e', 'E']) =>
                    {
                        "float"
                    }
                    _ => "int",
                };
                ShapeRefusal::NonObjectJson(kind)
            }
        }
        Value::Array(_) => ShapeRefusal::NonObject("list"),
        Value::Bool(_) => ShapeRefusal::NonObject("bool"),
        Value::Number(number) if number.is_f64() => ShapeRefusal::NonObject("float"),
        Value::Number(_) => ShapeRefusal::NonObject("int"),
        Value::Null => return Some((Map::new(), None)),
    };
    Some((Map::new(), Some(refusal)))
}

enum ArgumentObject {
    Native(Map<String, Value>),
    Relay,
}

fn read_argument_object(text: &str) -> Option<ArgumentObject> {
    if !text
        .trim_start_matches([' ', '\t', '\r', '\n'])
        .starts_with('{')
    {
        return None;
    }
    if let Ok(Value::Object(arguments)) = serde_json::from_str(text) {
        // The native Value must not send a rounded copy of a Python integer.
        return Some(if writes_an_integer_held_as_float(text.as_bytes()) {
            ArgumentObject::Relay
        } else {
            ArgumentObject::Native(arguments)
        });
    }
    json_decode_error(text)
        .is_none()
        .then_some(ArgumentObject::Relay)
}

fn project_uuid(project: Option<&str>) -> Result<Uuid> {
    project
        .context("REST caller context has no project")?
        .parse()
        .context("REST caller context project is not a UUID")
}
