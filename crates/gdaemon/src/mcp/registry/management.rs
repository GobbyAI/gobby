//! Dormant native management for external MCP registry rows.

pub(crate) mod files;
mod http;
mod store;
pub(crate) mod tools;

use std::sync::Arc;

use axum::http::StatusCode;
use gobby_ai::llm::{TextGenerationRequest, TextGenerationService};
use gobby_core::admission::Caller;
use gobby_core::config::exact_key_default;
use gobby_core::domain_error::{DomainError, DomainErrorClass, http as http_error};
use gobby_core::family::{ConfigEpoch, Extensions};
use gobby_core::mcp::ToolCaller;
use gobby_core::postgres_pool::Pool;
use gobby_core::project::GLOBAL_PROJECT_ID;
use gobby_core::route_family::BoxFut;
use gobby_obs::status::{ExternalMcpStatus, McpConnection};
use hyper_rustls::ConfigBuilderExt;
use serde_json::{Map, Value, json};
use tokio_rustls::rustls::{ClientConfig, crypto::ring};
use uuid::Uuid;

use super::import::github::{self, Source};
use super::lifecycle::{LifecycleEffect, ServerHealth};
use super::{ServerRow, list_runtime, template_list};
use crate::mcp::external::{ExternalBackend, RegistryEffectContext};
use crate::mcp::registry_hook::NativeToolsSlot;

pub(crate) use http::MCP_REGISTRY;
pub(in crate::mcp) use http::{BODY_LIMIT, RequestScope, request_scope, respond};

pub(in crate::mcp) const GLOBAL: Uuid = match Uuid::try_parse(GLOBAL_PROJECT_ID) {
    Ok(id) => id,
    Err(_) => panic!("invalid global project ID"),
};
const OPERATOR_REQUIRED: &str = "MCP server management requires operator authority";

/// Apply an effect to the exact server after the registry transaction commits.
pub(crate) type LifecyclePort =
    Arc<dyn Fn(Uuid, Uuid, LifecycleEffect) -> BoxFut<'static, ServerHealth> + Send + Sync>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Actor {
    Operator,
    BreakGlass,
    Project(Uuid),
}

impl Actor {
    fn http(caller: &Caller) -> Option<Self> {
        match caller {
            Caller::ApiKey { .. } | Caller::Browser { .. } => Some(Self::Operator),
            Caller::BreakGlass => Some(Self::BreakGlass),
            Caller::Agent(claims) => Uuid::try_parse(&claims.project_id).ok().map(Self::Project),
            _ => None,
        }
    }

    fn tool(caller: &ToolCaller) -> Option<Self> {
        match caller {
            ToolCaller::ApiKey { .. } | ToolCaller::Browser { .. } => Some(Self::Operator),
            ToolCaller::Session { project_id, .. } | ToolCaller::Agent { project_id, .. } => {
                Uuid::try_parse(project_id).ok().map(Self::Project)
            }
            _ => None,
        }
    }

    fn is_operator(self) -> bool {
        matches!(self, Self::Operator | Self::BreakGlass)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    List,
    Add,
    Update,
    Patch,
    Import,
    Remove,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Surface {
    Http,
    Tool,
}

pub(in crate::mcp) struct Reply {
    status: StatusCode,
    body: Value,
}

impl Reply {
    fn ok(body: Value) -> Self {
        Self {
            status: StatusCode::OK,
            body,
        }
    }

    fn failure(error: impl Into<String>) -> Self {
        Self::ok(json!({"success": false, "error": error.into()}))
    }

    fn detail(class: DomainErrorClass, error: impl Into<String>) -> Self {
        let error = DomainError::new(class, error);
        let (status, body) = http_error::parts_with(
            &error,
            |error| json!({"detail": {"success": false, "error": error.message()}}),
        );
        Self { status, body }
    }

    fn invalid(error: impl Into<String>) -> Self {
        Self::detail(DomainErrorClass::Validation, error)
    }

    fn unavailable() -> Self {
        Self::detail(DomainErrorClass::Unavailable, "MCP registry is unavailable")
    }

    fn unresolved_project() -> Self {
        let mut reply = Self::invalid("project_scope_unresolved");
        reply.body["detail"]["error_code"] = json!("project_scope_unresolved");
        reply
    }

    fn unknown(name: &str) -> Self {
        Self::detail(
            DomainErrorClass::Missing,
            format!("Server '{name}' not found"),
        )
    }
}

fn authorize(actor: Option<Actor>, operation: Operation) -> Result<Actor, Reply> {
    let actor = actor.ok_or_else(|| Reply {
        status: StatusCode::UNAUTHORIZED,
        body: json!({"detail": {"success": false, "error": "missing_auth"}}),
    })?;
    if operation != Operation::List && !actor.is_operator() {
        return Err(Reply::detail(
            DomainErrorClass::Forbidden,
            OPERATOR_REQUIRED,
        ));
    }
    Ok(actor)
}

pub(in crate::mcp) fn scope_label(project: Uuid) -> &'static str {
    if project == GLOBAL {
        "global"
    } else {
        "project"
    }
}

fn value_text<'a>(values: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    values.get(key)?.as_str().filter(|value| !value.is_empty())
}

fn validate(operation: Operation, name: &str, body: &Map<String, Value>) -> Result<(), Reply> {
    match operation {
        Operation::Add if value_text(body, "name").is_none_or(|name| name.trim().is_empty()) => {
            Err(Reply::invalid("Required field: name (string)"))
        }
        Operation::Add
            if value_text(body, "template").is_none()
                && value_text(body, "transport").is_none() =>
        {
            Err(Reply::invalid("Required fields: name, transport"))
        }
        Operation::Patch
            if enable_only(body) && !body.get("enabled").is_some_and(Value::is_boolean) =>
        {
            Err(Reply::invalid("Required field: enabled (boolean)"))
        }
        Operation::Update | Operation::Patch
            if body
                .get("name")
                .is_some_and(|value| value.as_str() != Some(name)) =>
        {
            Err(Reply::invalid("MCP server names cannot be changed"))
        }
        Operation::Import
            if ["from_project", "github_url", "query"]
                .iter()
                .all(|key| value_text(body, key).is_none()) =>
        {
            Err(Reply::invalid(
                "Specify at least one: from_project, github_url, or query",
            ))
        }
        _ => Ok(()),
    }
}

fn enable_only(body: &Map<String, Value>) -> bool {
    body.contains_key("enabled")
        && body
            .keys()
            .all(|key| matches!(key.as_str(), "enabled" | "scope" | "project_id"))
}

#[derive(Clone)]
pub(crate) struct Service {
    pool: Arc<Pool>,
    lifecycle: Option<Arc<LifecyclePort>>,
    external: Option<Arc<ExternalBackend>>,
    epoch: Option<ConfigEpoch>,
    model: Option<Arc<TextGenerationService>>,
    registry: Option<Arc<NativeToolsSlot>>,
}

impl Service {
    pub(crate) fn for_tools(pool: Arc<Pool>, extensions: &Extensions) -> Self {
        Self {
            pool,
            lifecycle: extensions.get(),
            external: extensions.get(),
            epoch: None,
            model: extensions.get(),
            registry: extensions.get(),
        }
    }

    fn project(
        actor: Actor,
        fallback: Option<Uuid>,
        selectors: &Map<String, Value>,
    ) -> Result<Uuid, Reply> {
        let scope = value_text(selectors, "scope");
        if !matches!(scope, None | Some("global" | "project")) {
            return Err(Reply::unresolved_project());
        }
        let requested = if scope == Some("global") {
            Some(GLOBAL)
        } else {
            value_text(selectors, "project_id")
                .map(Uuid::try_parse)
                .transpose()
                .map_err(|_| Reply::unresolved_project())?
        };
        if let Actor::Project(project) = actor {
            return match requested {
                None => Ok(project),
                Some(requested) if requested == project || requested == GLOBAL => Ok(requested),
                Some(_) => Err(Reply::detail(
                    DomainErrorClass::Forbidden,
                    "MCP project scope is forbidden",
                )),
            };
        }
        if scope == Some("project") && requested.or(fallback).is_none() {
            return Err(Reply::unresolved_project());
        }
        Ok(requested.or(fallback).unwrap_or(GLOBAL))
    }

    async fn execute(
        self,
        operation: Operation,
        surface: Surface,
        actor: Actor,
        fallback: Option<Uuid>,
        name: String,
        body: Map<String, Value>,
    ) -> Reply {
        let project = match Self::project(actor, fallback, &body) {
            Ok(project) => project,
            Err(reply) => return reply,
        };
        if actor.is_operator() && project != GLOBAL {
            match store::project_exists(&self.pool, project).await {
                Ok(true) => {}
                Ok(false) => return Reply::unresolved_project(),
                Err(_) => return Reply::unavailable(),
            }
        }
        match operation {
            Operation::List => self.list(project, surface).await,
            Operation::Import if value_text(&body, "from_project").is_none() => self
                .preview(project, body)
                .await
                .unwrap_or_else(|_| Reply::failure("Could not preview MCP server import")),
            _ => {
                let fence = self.external.as_ref().map(|backend| backend.capture());
                let commit =
                    store::mutate(self.pool, operation, surface, project, name, body).await;
                let Ok(mut commit) = commit else {
                    return Reply::unavailable();
                };
                for (id, effect) in commit.effects {
                    let health = if let Some(port) = &self.lifecycle {
                        port(project, id, effect).await
                    } else if let Some((backend, fence)) =
                        self.external.as_ref().zip(fence.as_ref())
                    {
                        let epoch = self.epoch.clone().unwrap_or_else(|| backend.config_epoch());
                        backend
                            .apply_registry_effect(
                                project,
                                id,
                                effect,
                                RegistryEffectContext {
                                    fence: fence.clone(),
                                    model: self.model.as_deref(),
                                    epoch: &epoch,
                                    oauth_operator: actor == Actor::Operator,
                                },
                            )
                            .await
                    } else {
                        continue;
                    };
                    if operation == Operation::Add {
                        commit.reply.body["connected"] = json!(health.connected);
                        if health.needs_configuration {
                            commit.reply.body["needs_configuration"] = json!(true);
                        }
                        if let Some(configure) = commit.reply.body["configure"].as_array_mut() {
                            for command in health.configure {
                                let command = Value::String(command);
                                if !configure.contains(&command) {
                                    configure.push(command);
                                }
                            }
                        }
                    }
                }
                commit.reply
            }
        }
    }

    async fn list(self, project: Uuid, surface: Surface) -> Reply {
        let Ok(rows) = list_runtime(&self.pool, project, false).await else {
            return Reply::unavailable();
        };
        let Some(templates) = template_list::list(&self.pool, project).await else {
            return Reply::unavailable();
        };
        let ids: Vec<Uuid> = rows.iter().filter_map(|row| row.template_id).collect();
        let Ok(template_names) = store::template_names(&self.pool, &ids).await else {
            return Reply::unavailable();
        };
        let inventory = self
            .external
            .as_ref()
            .and_then(|backend| backend.worker_inventory());
        if inventory.is_none()
            && self
                .external
                .as_ref()
                .is_some_and(|backend| backend.requires_worker_inventory())
        {
            return Reply::unavailable();
        }
        let native = self.registry.as_ref().and_then(|slot| slot.get());
        let internal: std::collections::BTreeSet<&str> = inventory
            .iter()
            .flat_map(|inventory| inventory.keys().map(String::as_str))
            .chain(
                native
                    .as_deref()
                    .into_iter()
                    .flat_map(|tools| tools.registry().servers().map(|(name, _)| name)),
            )
            .filter(|name| *name != "gobby")
            .collect();
        let mut entries: Vec<_> = internal
            .iter()
            .map(|name| match surface {
                Surface::Http => json!({
                    "name": name, "state": "connected", "transport": "internal",
                    "connected": true, "available": true
                }),
                Surface::Tool => json!({
                    "name": name, "state": "connected", "enabled": true, "transport": "internal"
                }),
            })
            .collect();
        let mut connected = entries.len();
        let connections = self
            .external
            .as_ref()
            .map(|backend| backend.connections())
            .unwrap_or_default();
        let listing_timeout = self.listing_timeout();
        for row in rows {
            if internal.contains(row.name.as_str()) {
                continue;
            }
            let template = row.template_id.and_then(|id| template_names.get(&id));
            let connection = connections.get(&row.id).copied().filter(|_| row.enabled);
            connected += usize::from(connection.is_some_and(|status| status.connected));
            let missing_secrets = self
                .external
                .as_ref()
                .filter(|_| {
                    surface == Surface::Http
                        && connection.is_some_and(|status| status.needs_configuration)
                })
                .map(|backend| backend.missing_secrets(row.id))
                .unwrap_or_default();
            entries.push(project_row(
                &row,
                template.map(String::as_str),
                surface,
                connection,
                &missing_secrets,
                listing_timeout,
            ));
        }
        let total = entries.len();
        let mut result = json!({
            "success": true, "servers": entries, "templates": templates,
            "total": total, "connected": connected
        });
        if surface == Surface::Tool {
            result["issues"] = json!([]);
        }
        Reply::ok(result)
    }

    fn listing_timeout(&self) -> f64 {
        let seconds = |key| {
            self.epoch
                .as_ref()
                .and_then(|epoch| epoch.active_values.get(key))
                .or_else(|| exact_key_default(key))
                .and_then(Value::as_f64)
                .filter(|value| value.is_finite() && *value > 0.0)
                .unwrap_or(30.0)
        };
        seconds("mcp_client_proxy.connect_timeout").max(seconds("mcp_client_proxy.tool_timeout"))
    }

    async fn preview(self, project: Uuid, body: Map<String, Value>) -> anyhow::Result<Reply> {
        let (source, key, input) = if let Some(repository) = value_text(&body, "github_url") {
            (Source::Repository(repository), "github_url", repository)
        } else if let Some(query) = value_text(&body, "query") {
            (Source::Search(query), "query", query)
        } else {
            return Ok(Reply::invalid(
                "Specify at least one: from_project, github_url, or query",
            ));
        };
        let Some(model) = &self.model else {
            return Ok(Reply::failure("LLM service not available"));
        };
        let tls = ClientConfig::builder_with_provider(Arc::new(ring::default_provider()))
            .with_safe_default_protocol_versions()?
            .with_webpki_roots()
            .with_no_client_auth();
        let documentation = github::documentation(source, None, tls).await?;
        let request = TextGenerationRequest {
            caller: Some("mcp_import".into()),
            total_timeout_seconds: Some(30.0),
            ..Default::default()
        };
        let inputs = Map::from_iter([(key.into(), json!(input))]);
        let mut result = github::generate_preview(
            model,
            request,
            &self.pool,
            project,
            key,
            inputs,
            &documentation,
        )
        .await?;
        if let Some(config) = result.get_mut("config").and_then(Value::as_object_mut) {
            for key in ["env", "headers"] {
                if let Some(mapping) = config.get_mut(key) {
                    *mapping = json!(public_refs(Some(mapping)));
                }
            }
        }
        Ok(Reply::ok(result))
    }
}

fn project_row(
    row: &ServerRow,
    template: Option<&str>,
    surface: Surface,
    connection: Option<McpConnection>,
    missing_secrets: &[String],
    listing_timeout: f64,
) -> Value {
    let initial_state = if row.enabled { "pending" } else { "disabled" };
    let state = connection.map_or(initial_state, McpConnection::state);
    let connected = connection.is_some_and(|status| status.connected);
    let timeout = row.connect_timeout.unwrap_or(30.0);
    if surface == Surface::Tool {
        return json!({
            "name": row.name, "state": state, "enabled": row.enabled, "transport": row.transport,
            "scope": scope_label(row.project_id), "template": template
        });
    }
    json!({
        "name": row.name, "id": row.id, "state": state, "transport": row.transport,
        "connected": connected, "available": true, "project_id": row.project_id,
        "scope": scope_label(row.project_id), "template": template,
        "template_values": public_refs(row.template_values.as_ref()), "missing_secrets": missing_secrets,
        "description": row.description, "url": row.url, "command": row.command, "args": row.args,
        "env": public_refs(row.env.as_ref()), "headers": public_refs(row.headers.as_ref()),
        "enabled": row.enabled, "requires_oauth": row.requires_oauth, "oauth_provider": row.oauth_provider,
        "connect_timeout": timeout, "discovery_timeout": timeout + listing_timeout
    })
}

fn secret_ref(value: &str) -> bool {
    value.strip_prefix("$secret:").is_some_and(|name| {
        !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
    })
}

fn public_refs(value: Option<&Value>) -> Option<Map<String, Value>> {
    let mapping = value?.as_object()?;
    let filtered: Map<_, _> = mapping
        .iter()
        .filter(|(_, value)| value.as_str().is_some_and(secret_ref))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    (!filtered.is_empty()).then_some(filtered)
}
