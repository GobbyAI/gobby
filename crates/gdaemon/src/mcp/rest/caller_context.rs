//! Caller-context lookup and REST refusal mapping.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Response, StatusCode, request::Parts};
use gobby_core::admission::{self, Admission, AgentClaims, Caller, Refusal, py_strip};
use gobby_core::postgres_pool::Pool;
use gobby_core::project::GLOBAL_PROJECT_ID;
use gobby_core::route_family::BoxFut;
use gobby_sessions::SessionServices;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::front_door::FrontDoorState;
use crate::mcp::authority::AuthorityClass;
use crate::mcp::caller_sessions::{
    AgentResolutionError, HubCallerSessions, OperatorResolutionError, resolve_rest_agent,
    validate_rest_terminal_header,
};
use crate::mcp::compat_client::{CompatClient, CompatError, ContextReply, ContextReq};
use crate::mcp::dispatch::OperatorAfterCaller;
use crate::mcp::registry::template_list::existing_project;
use crate::mcp::session::OwnerKey;
use crate::mcp::{rest_shapes, surface};

pub(super) enum NoContext {
    Refused(Box<Response<Body>>),
    Unavailable(Box<Response<Body>>),
}

/// Break-glass admission carries no session for a REST wrapper to use.
pub(super) fn break_glass_wrapper_refusal(parts: &Parts) -> Option<Response<Body>> {
    (matches!(
        admission::of(parts),
        Admission::Admitted(Caller::BreakGlass)
    ) && parts.headers.contains_key(super::WRAPPER_HEADER))
    .then(|| surface::session_required(&parts.headers))
}

/// A fixture hold after the worker has returned context and before the route reads it.
pub trait ContextBarrier: Send + Sync {
    fn hold_context(&self) -> BoxFut<'_, ()>;
}

/// A timed-out or malformed worker reply fails closed before any call or policy pass.
pub(super) async fn resolve_context(
    state: &FrontDoorState,
    client: &CompatClient,
    parts: &Parts,
    arguments: Value,
    body: &Value,
) -> Result<ContextReply, NoContext> {
    let request = ContextReq {
        surface: "rest".to_owned(),
        arguments,
        body: Some(body.clone()),
        session_id: None,
        project_id: None,
    };
    let reply = client.context(parts, request).await;
    if let Some(barrier) = state.context.extension::<Arc<dyn ContextBarrier>>() {
        barrier.hold_context().await;
    }
    match reply {
        Ok(reply) => Ok(reply),
        Err(error) if error.is_shutdown_refusal() => Err(NoContext::Refused(Box::new(
            rest_shapes::shutdown_in_progress(),
        ))),
        Err(CompatError::Status(status, refusal)) if status < 500 => {
            let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
            Err(NoContext::Refused(Box::new(rest_shapes::answer(
                status, &refusal,
            ))))
        }
        Err(_) => Err(NoContext::Unavailable(Box::new(
            state.backend_unavailable(),
        ))),
    }
}

/// An operator's context, the project its request settles on, and for a full browser login the
/// session it may set up. An API key names no session over REST, so it gets none.
pub(super) async fn operator_context(
    state: &FrontDoorState,
    ready: &super::Ready<'_>,
    store: &HubCallerSessions,
    class: AuthorityClass,
    parts: &Parts,
    body: &Value,
    wrapper: bool,
) -> Result<(ContextReply, String, Option<OperatorAfterCaller>), NoContext> {
    let machine = ready.tools.machine();
    let mut reply = resolve_operator_context(state, store, class, parts, wrapper, machine).await?;
    // Read before the request's own selectors settle the project: this one is the session's.
    let id = |text: &Option<String>| Uuid::parse_str(text.as_deref()?).ok();
    let setup = OwnerKey::of(&parts.extensions)
        .filter(|owner| matches!(owner, OwnerKey::Browser { .. }))
        .zip(id(&reply.session_id).zip(id(&reply.project_id)))
        .map(|(owner, (session, project))| OperatorAfterCaller {
            owner,
            session,
            project,
        });
    let project = settle_operator_project(ready.pool, parts, body, &mut reply).await?;
    Ok((reply, project, setup))
}

pub(super) async fn resolve_operator_context(
    state: &FrontDoorState,
    store: &HubCallerSessions,
    class: AuthorityClass,
    parts: &Parts,
    wrapper: bool,
    local_machine: Option<&str>,
) -> Result<ContextReply, NoContext> {
    // Python lists every tool without checking the session's run (discovery.py:245).
    let needs_run = parts.uri.path() != super::TOOLS_PATH;
    match store
        .resolve_rest_operator(class, &parts.headers, wrapper, needs_run)
        .await
    {
        Ok((scope, backfill)) => {
            if let Some(metadata) = backfill
                && let Some(session) = scope
                    .session
                    .as_deref()
                    .and_then(|id| Uuid::parse_str(id).ok())
                && let Some(project) = scope
                    .project
                    .as_deref()
                    .and_then(|id| Uuid::parse_str(id).ok())
                && let Some(machine) = local_machine.and_then(|id| Uuid::parse_str(id).ok())
                && let Some(services) = SessionServices::from_context(&state.context)
            {
                services
                    .backfill_operator_terminal_context(session, project, machine, &metadata)
                    .await;
            }
            Ok(ContextReply {
                session_id: scope.session,
                project_id: scope.project,
                dispatch_project_id: scope.dispatch_project,
                server_resolution: None,
            })
        }
        Err(
            OperatorResolutionError::SessionRequired | OperatorResolutionError::ProjectNotFound(_),
        ) => Err(NoContext::Refused(Box::new(surface::session_required(
            &parts.headers,
        )))),
        Err(OperatorResolutionError::SelectorForbidden) => {
            Err(NoContext::Refused(Box::new(rest_shapes::answer(
                StatusCode::FORBIDDEN,
                &json!({
                    "error": "Session selection requires a credential bound to that session",
                    "code": "session_requires_bound_credential",
                }),
            ))))
        }
        Err(OperatorResolutionError::RunIdentity(detail)) => Err(NoContext::Refused(Box::new(
            rest_shapes::answer(StatusCode::FORBIDDEN, &json!({"detail": detail})),
        ))),
        Err(OperatorResolutionError::StoreUnavailable) => Err(NoContext::Unavailable(Box::new(
            state.backend_unavailable(),
        ))),
    }
}

/// Settles the request scope of an operator's call as Python's `resolve_request_scope` does:
/// an explicit global scope, the session's or header's project, an existing `project_id`, then
/// the global project. The body's selectors come before the query's.
///
/// A call of an external server runs in that project. A Native tool keeps its ambient
/// project, which only a `project_id` in the body fills: the global fallback never does.
pub(super) async fn settle_operator_project(
    pool: &Pool,
    parts: &Parts,
    body: &Value,
    reply: &mut ContextReply,
) -> Result<String, NoContext> {
    let selector = |name: &str| {
        let value = match body.get(name) {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => Some(py_strip(text).to_owned()),
            Some(other) => Some(other.to_string()),
        };
        value
            .filter(|value| !value.is_empty())
            .or_else(|| super::query_param(parts, name).map(|value| py_strip(&value).to_owned()))
            .filter(|value| !value.is_empty())
    };
    let unresolved = || {
        NoContext::Refused(Box::new(rest_shapes::answer(
            StatusCode::BAD_REQUEST,
            &json!({"detail": {
                "success": false,
                "error": "project_scope_unresolved",
                "error_code": "project_scope_unresolved",
            }}),
        )))
    };
    let known = reply
        .project_id
        .clone()
        .or_else(|| reply.dispatch_project_id.clone());
    let in_body = body
        .get("project_id")
        .and_then(Value::as_str)
        .is_some_and(|value| !py_strip(value).is_empty());
    let fills_ambient = known.is_none() && in_body;
    let scope = selector("scope");
    let project = if scope.as_deref() == Some("global") {
        GLOBAL_PROJECT_ID.to_owned()
    } else if let Some(known) = known {
        known
    } else if let Some(named) = selector("project_id") {
        existing_project(pool, &named)
            .await
            .ok_or_else(unresolved)?
            .to_string()
    } else if scope.as_deref() == Some("project") {
        return Err(unresolved());
    } else {
        GLOBAL_PROJECT_ID.to_owned()
    };
    if fills_ambient {
        reply.project_id = Some(project.clone());
        reply.dispatch_project_id = Some(project.clone());
    }
    Ok(project)
}

pub(super) async fn resolve_agent_context(
    state: &FrontDoorState,
    pool: &Pool,
    claims: &AgentClaims,
    parts: &Parts,
    body: &Value,
    wrapper: bool,
) -> Result<ContextReply, NoContext> {
    if validate_rest_terminal_header(&parts.headers, wrapper).is_err() {
        return Err(NoContext::Refused(Box::new(surface::session_required(
            &parts.headers,
        ))));
    }
    let (session, project) = match resolve_rest_agent(pool, claims).await {
        Ok(binding) => binding,
        Err(AgentResolutionError::Unavailable) => {
            return Err(NoContext::Unavailable(Box::new(
                state.backend_unavailable(),
            )));
        }
        Err(AgentResolutionError::Inactive) => {
            return Err(NoContext::Refused(Box::new(
                Refusal::new(StatusCode::UNAUTHORIZED, Some("run_inactive")).into_response(),
            )));
        }
        Err(AgentResolutionError::RunIdentity(detail)) => {
            return Err(NoContext::Refused(Box::new(rest_shapes::answer(
                StatusCode::FORBIDDEN,
                &json!({"detail": detail}),
            ))));
        }
    };
    // Python ignores a competing project selector once a session binds the project. The
    // explicit global view is a request scope, while dispatch still follows the session.
    let body_scope = body
        .get("scope")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let query_scope = super::query_param(parts, "scope");
    let project = project.to_string();
    let scope = match body_scope.or(query_scope.as_deref().map(str::trim)) {
        Some("global") => GLOBAL_PROJECT_ID.to_owned(),
        _ => project.clone(),
    };
    Ok(ContextReply {
        session_id: Some(session.to_string()),
        project_id: Some(scope),
        dispatch_project_id: Some(project),
        server_resolution: None,
    })
}
