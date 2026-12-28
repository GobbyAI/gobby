//! Caller-context lookup and REST refusal mapping.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Response, StatusCode, request::Parts};
use gobby_core::route_family::BoxFut;
use gobby_sessions::SessionServices;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::front_door::FrontDoorState;
use crate::mcp::authority::AuthorityClass;
use crate::mcp::caller_sessions::{HubCallerSessions, OperatorResolutionError};
use crate::mcp::compat_client::{CompatClient, CompatError, ContextReply, ContextReq};
use crate::mcp::{rest_shapes, surface};

pub(super) enum NoContext {
    Refused(Box<Response<Body>>),
    Unavailable(Box<Response<Body>>),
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

pub(super) async fn resolve_operator_context(
    state: &FrontDoorState,
    store: &HubCallerSessions,
    class: AuthorityClass,
    parts: &Parts,
    wrapper: bool,
    local_machine: Option<&str>,
) -> Result<ContextReply, NoContext> {
    match store
        .resolve_rest_operator(class, &parts.headers, wrapper)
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
        Err(OperatorResolutionError::StoreUnavailable) => Err(NoContext::Unavailable(Box::new(
            state.backend_unavailable(),
        ))),
    }
}
