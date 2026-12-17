use std::net::SocketAddr;
use std::time::Instant;

use axum::body::Body;
use axum::extract::Query;
use axum::http::{Method, Request, Response, StatusCode, request::Parts};
use axum::response::IntoResponse;
use axum::{Json, Router};
use gobby_core::admission::{self, Admission, Caller};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::mcp::ToolCaller;
use gobby_core::route_family::{
    BoxFut, Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim, RouteFamily,
};
use serde_json::{Value, json};

use crate::serve::native_reload::{ReloadRequest, WorkflowReload};

use super::FrontDoorState;

const PATH: &str = "/api/admin/workflows/reload";
const CLAIMS: [RouteClaim; 1] = [RouteClaim {
    method: Some(Method::POST),
    path: PathMatch::Exact(PATH),
    gate: Gate::AfterRefusal,
    credential: Credential::AfterAuthenticate,
    peer: PeerRule::Any,
    kind: Kind::Any,
}];

pub(super) struct WorkflowReloadFamily;

impl RouteFamily<FrontDoorState> for WorkflowReloadFamily {
    fn name(&self) -> &'static str {
        "pipelines"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new()
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Proxy
    }

    fn claims(&self, parts: &Parts) -> bool {
        parts.method == Method::POST && parts.uri.path() == PATH
    }

    fn route_claims(&self) -> &'static [RouteClaim] {
        &CLAIMS
    }

    fn serve_claim<'a>(
        &'a self,
        state: &'a FrontDoorState,
        _peer: SocketAddr,
        request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        Box::pin(async move { Err(reload(state, request.into_parts().0).await) })
    }
}

async fn reload(state: &FrontDoorState, parts: Parts) -> Response<Body> {
    let started = Instant::now();
    let caller = match admission::of(&parts) {
        Admission::Admitted(Caller::ApiKey { user_id, .. }) => ToolCaller::ApiKey {
            user_id: user_id.clone(),
        },
        Admission::Admitted(Caller::Browser { user_id }) => ToolCaller::Browser {
            user_id: user_id.clone(),
        },
        Admission::Admitted(Caller::DaemonOwned { launcher, .. }) => ToolCaller::DaemonOwned {
            launcher: launcher.clone(),
        },
        Admission::Rejected(refusal) => return refusal.clone().into_response(),
        Admission::Unauthenticated => {
            return admission::Refusal::new(StatusCode::UNAUTHORIZED, Some("missing_auth"))
                .into_response();
        }
        Admission::Admitted(_) => {
            return admission::Refusal::new(StatusCode::FORBIDDEN, Some("forbidden"))
                .into_response();
        }
    };
    let Some(service) = state.context.extension::<WorkflowReload>() else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Workflow registry not available",
        );
    };
    let Query(args) = match Query::<ReloadRequest>::try_from_uri(&parts.uri) {
        Ok(query) => query,
        Err(_) => {
            return error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Invalid workflow reload query",
            );
        }
    };
    match service.reload(Some(&caller), None, args).await {
        Ok(details) => Json(json!({
            "status": "success",
            "message": "Workflow cache reloaded",
            "details": details,
            "response_time_ms": started.elapsed().as_secs_f64() * 1000.0,
        }))
        .into_response(),
        Err(cause) => {
            tracing::warn!(target: "gobby.workflows", ?cause, "HTTP workflow reload failed");
            error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to reload cache")
        }
    }
}

fn error(status: StatusCode, message: &'static str) -> Response<Body> {
    (
        status,
        Json::<Value>(json!({"status": "error", "message": message})),
    )
        .into_response()
}
