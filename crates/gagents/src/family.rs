//! Native checkout and agents run list and running list route claims, dormant unless
//! explicitly activated.

use crate::{
    admission::agent_http_admission_class,
    checkout_cleanup, checkout_create,
    checkout_gate::Principal,
    checkout_queries, checkout_sync,
    deletion::{self, Kind as CheckoutKind, Options, Outcome},
    effects::LocalRemovalSurface,
    recovery::RecoveryBatch,
    run_list_route::list_runs,
    running_route::list_running,
};
use axum::{
    Router,
    body::Body,
    http::{Method, Request, Response, StatusCode, request::Parts},
};
use gobby_core::{
    family::{
        FamilyContext,
        lifecycle::{Activation, HookError, StopFailure, StopMode},
    },
    route_family::{BoxFut, Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim, RouteFamily},
};
use serde_json::{Value, json};
use std::{net::SocketAddr, sync::Mutex, time::Duration};
use tokio::task::JoinHandle;
use uuid::Uuid;

const CLAIMS: &[RouteClaim] = &[
    read_claim(checkout_queries::WORKTREES),
    read_claim(checkout_queries::WORKTREE_STATS),
    read_claim(checkout_queries::CLONES),
    RouteClaim {
        method: Some(Method::POST),
        path: PathMatch::Exact(checkout_cleanup::HTTP_PATH),
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    },
    RouteClaim {
        method: Some(Method::POST),
        path: PathMatch::Exact(checkout_create::HTTP_PATH),
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    },
    RouteClaim {
        method: Some(Method::DELETE),
        path: PathMatch::Template("/api/source-control/worktrees/{}"),
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    },
    RouteClaim {
        method: Some(Method::DELETE),
        path: PathMatch::Template("/api/source-control/clones/{}"),
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    },
    sync_claim("/api/source-control/worktrees/{}/sync"),
    sync_claim("/api/source-control/clones/{}/sync"),
];

const fn sync_claim(path: &'static str) -> RouteClaim {
    RouteClaim {
        method: Some(Method::POST),
        path: PathMatch::Template(path),
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    }
}

const fn read_claim(path: &'static str) -> RouteClaim {
    RouteClaim {
        method: Some(Method::GET),
        path: PathMatch::Exact(path),
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    }
}

struct State {
    context: FamilyContext,
    pending_recovery: Option<RecoveryBatch>,
    recovery: Option<JoinHandle<()>>,
}

impl State {
    fn new(context: &FamilyContext) -> Self {
        Self {
            context: context.clone(),
            pending_recovery: None,
            recovery: None,
        }
    }

    fn schedule_recovery(&mut self, batch: RecoveryBatch) {
        let context = self.context.clone();
        self.recovery = Some(tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            batch.run(&context).await;
        }));
    }
}

/// One stateful checkout family per daemon process.
pub struct CheckoutsFamily {
    state: Mutex<Option<State>>,
}

/// The registered family; its default backend remains Proxy.
pub static CHECKOUTS: CheckoutsFamily = CheckoutsFamily::new();

impl CheckoutsFamily {
    pub const fn new() -> Self {
        Self {
            state: Mutex::new(None),
        }
    }
}
impl Default for CheckoutsFamily {
    fn default() -> Self {
        Self::new()
    }
}
impl Drop for CheckoutsFamily {
    fn drop(&mut self) {
        if let Some(recovery) = self
            .state
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .and_then(|state| state.recovery)
        {
            recovery.abort();
        }
    }
}

const RUN_LIST: &str = "/api/agents/runs";
const RUNNING_LIST: &str = "/api/agents/running";

const AGENT_CLAIMS: &[RouteClaim] = &[
    RouteClaim {
        method: Some(Method::GET),
        path: PathMatch::Exact(RUN_LIST),
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    },
    RouteClaim {
        method: Some(Method::GET),
        path: PathMatch::Exact(RUNNING_LIST),
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    },
];

/// The agents family, declared and not registered.
///
/// It declares two claims, the run list and the running list, which serve only once the
/// family is registered and Native; until then the daemon serves every agents route through
/// the proxy. The agents rows add its other routes and claims and its registration.
pub struct AgentsFamily {
    context: Mutex<Option<FamilyContext>>,
}

/// The one agents family.
pub static AGENTS: AgentsFamily = AgentsFamily::new();

impl AgentsFamily {
    pub const fn new() -> Self {
        Self {
            context: Mutex::new(None),
        }
    }
}
impl Default for AgentsFamily {
    fn default() -> Self {
        Self::new()
    }
}

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for AgentsFamily {
    fn name(&self) -> &'static str {
        "agents"
    }
    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/agents"]
    }
    fn router(&self) -> Router<S> {
        Router::new()
    }
    fn claims(&self, parts: &Parts) -> bool {
        AGENT_CLAIMS
            .iter()
            .any(|c| c.matches(&parts.method, parts.uri.path(), false))
    }
    fn route_claims(&self) -> &'static [RouteClaim] {
        AGENT_CLAIMS
    }
    fn start<'a>(&'a self, ctx: &'a FamilyContext) -> BoxFut<'a, Result<(), HookError>> {
        Box::pin(async move {
            *self.context.lock().unwrap_or_else(|e| e.into_inner()) = Some(ctx.clone());
            Ok(())
        })
    }
    fn serve_claim<'a>(
        &'a self,
        _state: &'a S,
        _peer: SocketAddr,
        request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        Box::pin(async move {
            let (parts, _) = request.into_parts();
            if let Err(refusal) = agent_http_admission_class(&parts) {
                return Err(refusal.into_response());
            }
            let served = self
                .context
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .and_then(|ctx| Some((ctx.serve_pool()?, ctx.home().to_path_buf())));
            let Some((pool, home)) = served else {
                return Err(response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({"detail": "hub unavailable"}),
                ));
            };
            // A claimed request is one of the two exact paths, so any other is the run list.
            if parts.uri.path() == RUNNING_LIST {
                Err(list_running(&pool, &home).await)
            } else {
                Err(list_runs(&pool, &home, parts.uri.query()).await)
            }
        })
    }
}

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for CheckoutsFamily {
    fn name(&self) -> &'static str {
        "checkouts"
    }
    fn prefixes(&self) -> &'static [&'static str] {
        &[
            "/api/source-control/worktrees",
            "/api/source-control/clones",
        ]
    }
    fn router(&self) -> Router<S> {
        Router::new()
    }
    fn claims(&self, parts: &Parts) -> bool {
        CLAIMS
            .iter()
            .any(|c| c.matches(&parts.method, parts.uri.path(), false))
    }
    fn route_claims(&self) -> &'static [RouteClaim] {
        CLAIMS
    }
    fn start<'a>(&'a self, ctx: &'a FamilyContext) -> BoxFut<'a, Result<(), HookError>> {
        Box::pin(async move {
            if self
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some()
            {
                return Ok(());
            }
            let batch = match RecoveryBatch::capture(ctx).await {
                Ok(batch) => batch,
                Err(_) => {
                    tracing::warn!(
                        target: "gobby",
                        "Checkout startup recovery could not read pending deletions"
                    );
                    None
                }
            };
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.is_none() {
                let mut started = State::new(ctx);
                if let Some(batch) = batch {
                    if batch.awaits_first_lease(ctx) {
                        started.pending_recovery = Some(batch);
                    } else {
                        started.schedule_recovery(batch);
                    }
                }
                *state = Some(started);
            }
            Ok(())
        })
    }
    fn activate<'a>(
        &'a self,
        activation: &'a mut Activation<'_>,
    ) -> BoxFut<'a, Result<(), HookError>> {
        Box::pin(async move {
            let ctx = activation.ctx();
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let started = state.get_or_insert_with(|| State::new(ctx));
            if let Some(batch) = started
                .pending_recovery
                .take()
                .and_then(|batch| batch.admit(ctx))
            {
                started.schedule_recovery(batch);
            }
            Ok(())
        })
    }
    fn deactivate<'a>(&'a self, _mode: StopMode) -> BoxFut<'a, Result<(), StopFailure>> {
        Box::pin(async move {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(recovery) = state.and_then(|state| state.recovery) {
                recovery.abort();
                let _ = recovery.await;
            }
            Ok(())
        })
    }
    fn serve_claim<'a>(
        &'a self,
        _state: &'a S,
        _peer: SocketAddr,
        request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        Box::pin(async move {
            let ctx = self
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .map(|state| state.context.clone());
            Err(serve(ctx.as_ref(), request).await)
        })
    }
}

fn response(status: StatusCode, body: Value) -> Response<Body> {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .expect("static JSON response headers")
}
async fn serve(ctx: Option<&FamilyContext>, request: Request<Body>) -> Response<Body> {
    let (parts, body) = request.into_parts();
    let caller = match agent_http_admission_class(&parts) {
        Ok(caller) => caller,
        Err(refusal) => return refusal.into_response(),
    };
    let path = parts.uri.path();
    if parts.method == Method::POST && path == checkout_create::HTTP_PATH {
        let (status, body) = checkout_create::http(ctx, body).await;
        return response(status, body);
    }
    if parts.method == Method::POST && path == checkout_cleanup::HTTP_PATH {
        let Some(ctx) = ctx else {
            return response(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"detail":"Checkout storage not available"}),
            );
        };
        return match checkout_cleanup::http(ctx, caller, parts.uri.query()).await {
            Ok(value) => response(StatusCode::OK, value),
            Err(error) => response(
                gobby_core::domain_error::http::status(error.class()),
                json!({"detail":error.detail().cloned().unwrap_or_else(|| json!(error.message()))}),
            ),
        };
    }
    if parts.method == Method::GET && checkout_queries::is_http_path(path) {
        let Some(ctx) = ctx else {
            return response(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"detail":"Checkout storage not available"}),
            );
        };
        return match checkout_queries::http(ctx, caller, path, parts.uri.query()).await {
            Ok(value) => response(StatusCode::OK, value),
            Err(error) => response(
                gobby_core::domain_error::http::status(error.class()),
                json!({"detail":error.detail().cloned().unwrap_or_else(|| json!(error.message()))}),
            ),
        };
    }
    if parts.method == Method::POST
        && let Some((status, body)) =
            checkout_sync::http(ctx, caller, path, parts.uri.query()).await
    {
        return response(status, body);
    }
    let (kind, id) = if let Some(id) = path.strip_prefix("/api/source-control/worktrees/") {
        (CheckoutKind::Worktree, id)
    } else if let Some(id) = path.strip_prefix("/api/source-control/clones/") {
        (CheckoutKind::Clone, id)
    } else {
        return response(
            StatusCode::NOT_FOUND,
            json!({"detail":"Checkout not found"}),
        );
    };
    let Ok(id) = id.parse::<Uuid>() else {
        return response(
            StatusCode::NOT_FOUND,
            json!({"detail":"Checkout not found"}),
        );
    };
    let Some(ctx) = ctx else {
        return response(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"detail":"Checkout storage not available"}),
        );
    };
    let merged_into = parts.uri.query().and_then(|query| {
        form_urlencoded::parse(query.as_bytes())
            .find(|(key, _)| key == "merged_into")
            .map(|(_, value)| value.into_owned())
    });
    let options = Options {
        merged_into,
        ..Options::default()
    };
    match deletion::delete(
        ctx,
        kind,
        id,
        None,
        Some(&Principal::Route(caller.clone())),
        options,
        LocalRemovalSurface::Http,
    )
    .await
    {
        Ok(Outcome::Missing) => response(
            StatusCode::NOT_FOUND,
            json!({"detail":"Checkout not found"}),
        ),
        Ok(Outcome::Removed { remote, .. }) => response(
            StatusCode::OK,
            if remote || matches!(kind, CheckoutKind::Worktree) {
                json!({"success":true,"id":id,"git_deleted":true})
            } else {
                json!({"success":true,"id":id,"message":format!("Deleted clone {id}")})
            },
        ),
        Ok(Outcome::Refused(value) | Outcome::Incomplete(value)) => {
            if let Some(stage) = value.get("stage") {
                let status = if value["error_code"] == "node_offline" {
                    StatusCode::SERVICE_UNAVAILABLE
                } else {
                    StatusCode::BAD_GATEWAY
                };
                return response(
                    status,
                    json!({"detail":{"error_code":value["error_code"],"stage":stage}}),
                );
            }
            if value.get("error").is_none() && value.get("error_code").is_some() {
                return response(
                    StatusCode::CONFLICT,
                    json!({"detail":{"success":false,"id":id,"error_code":value["error_code"]}}),
                );
            }

            if matches!(kind, CheckoutKind::Clone) {
                return response(StatusCode::CONFLICT, json!({"detail": value}));
            }

            let mut detail = json!({"success":false,"id":id,"git_deleted":value.get("git_deleted").and_then(Value::as_bool).unwrap_or(false),"git_error":value.get("error"),"message":"Git worktree deletion failed; DB record was preserved"});
            if let Some(code) = value.get("error_code") {
                detail["error_code"] = code.clone();
            }
            response(StatusCode::CONFLICT, json!({"detail":detail}))
        }
        Err(error) => response(
            gobby_core::domain_error::http::status(error.class()),
            json!({"detail":error.message()}),
        ),
    }
}
