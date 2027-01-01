//! A verified, unbound permission for the two external REST call routes.

use std::sync::Arc;

use axum::http::{StatusCode, request::Parts};
use gobby_core::admission::{self, Admission, Caller};
use serde_json::json;
use uuid::Uuid;

use super::{CallRequest, NoContext, Outcome, Ready, rest_shapes, settle_operator_project};
use crate::front_door::FrontDoorState;
use crate::mcp::compat_client::{ContextReply, REQUEST_MAX_BYTES};
use crate::mcp::dispatch::{CallContext, CanonicalCall};
use crate::mcp::external::{self, GatewayCall};
use crate::mcp::registry::template_list::project_header;

pub(in crate::mcp) struct ExternalRestScope(Uuid);

impl ExternalRestScope {
    pub(in crate::mcp) fn project(&self) -> Uuid {
        self.0
    }
}

pub(super) fn owns_call(ready: &Ready<'_>, parts: &Parts) -> bool {
    ready.tools.external().is_some()
        && matches!(
            admission::of(parts),
            Admission::Admitted(Caller::BreakGlass)
        )
}

pub(super) fn unreadable(state: &FrontDoorState, owned: bool) -> Outcome {
    if !owned {
        return Outcome::Relay;
    }
    rest_shapes::count(&state.context, rest_shapes::Counter::Total);
    Outcome::Answer(rest_shapes::refused(
        StatusCode::BAD_REQUEST,
        "Invalid external MCP tool request",
    ))
}

pub(super) async fn dispatch(
    state: &FrontDoorState,
    ready: &Ready<'_>,
    request: CallRequest<'_>,
) -> Outcome {
    let CallRequest {
        mut rest,
        parts,
        body,
        served,
        cli_internal,
        budget,
        ..
    } = request;
    if !owns_call(ready, parts) {
        return Outcome::Relay;
    }
    let internal = |server: &str| ready.tools.is_internal_server(server);
    if rest.server_id.is_none() && internal(&rest.server) {
        return Outcome::Relay;
    }

    let mut reply = ContextReply {
        session_id: None,
        project_id: project_header(&parts.headers),
        dispatch_project_id: None,
        server_resolution: None,
    };
    let project = match settle_operator_project(ready.pool, parts, &body, &mut reply).await {
        Ok(project) => project,
        Err(NoContext::Refused(response)) => return Outcome::Answer(*response),
        Err(NoContext::Unavailable(response)) => return Outcome::ContextUnavailable(*response),
    };
    let Ok(project_id) = project.parse() else {
        return Outcome::Answer(rest_shapes::answer(
            StatusCode::BAD_REQUEST,
            &json!({"detail": {
                "success": false,
                "error": "project_scope_unresolved",
                "error_code": "project_scope_unresolved",
            }}),
        ));
    };
    if let Some(server_id) = rest.server_id.clone() {
        match rest.resolve_id(ready.pool, Some(&project)).await {
            Ok(true) => {}
            Ok(false) if internal(&rest.caller_server) => return Outcome::Relay,
            Ok(false) => return Outcome::Answer(rest_shapes::unknown_server_reply(&server_id)),
            Err(_) => return Outcome::ContextUnavailable(state.backend_unavailable()),
        }
    }
    if internal(&rest.server) {
        return Outcome::Relay;
    }
    if ready.tools.external_for(&rest.server).is_none() {
        return Outcome::ContextUnavailable(state.backend_unavailable());
    }
    let timeout = Some(super::tool_timeout(ready.pool).await);
    let encoded = rest.outbound(&body, cli_internal, timeout);
    if encoded.len() > REQUEST_MAX_BYTES {
        let answer =
            rest_shapes::request_too_large(&rest.server, &rest.tool, encoded.chars().count());
        return Outcome::Answer(crate::mcp::request_budget::tag_reply(&answer));
    }
    if let Some(refusal) = rest.shape_refusal {
        return match rest
            .shape_answer(refusal, ready.tools, ready.pool, Some(&project), true)
            .await
        {
            Ok(answer) => Outcome::Answer(answer),
            Err(_) => Outcome::ContextUnavailable(state.backend_unavailable()),
        };
    }
    if let Some(budget) = &budget {
        budget.context_done();
    }
    let mut context =
        CallContext::new(String::new(), Some(project)).with_cli_internal(cli_internal);
    context.request_budget = budget;
    let canonical = CanonicalCall {
        server: rest.server,
        tool: rest.tool,
        arguments: rest.arguments,
    };
    let caller = CanonicalCall {
        server: rest.caller_server,
        ..canonical.clone()
    };
    let answer = external::dispatch(
        Arc::clone(ready.tools),
        GatewayCall {
            context,
            caller,
            canonical,
            served,
            enforce: false,
            offload: rest.offload,
            cli_internal,
            intent: rest.intent,
            timeout,
            discovery: None,
            break_glass: Some(ExternalRestScope(project_id)),
        },
        ready.cancel,
        None,
        None,
        None,
    )
    .await;
    Outcome::Answer(rest_shapes::dispatch_reply(state, answer))
}
