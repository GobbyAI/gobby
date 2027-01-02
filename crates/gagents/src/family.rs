//! Native checkout and agent route claims, dormant unless explicitly activated.

use crate::{
    admission::agent_http_admission_class,
    agent_mutation_routes, checkout_cleanup, checkout_create,
    checkout_gate::Principal,
    checkout_queries, checkout_sync,
    deletion::{self, Kind as CheckoutKind, Options, Outcome},
    effects::LocalRemovalSurface,
    operator_cleanup_preview::cleanup_preview,
    operator_run_reads,
    recovery::{RecoveryBatch, WorktreeRecoverySlot},
    run_list_route::list_runs,
    running_route::list_running,
};
use axum::{
    Router,
    body::Body,
    http::{Method, Request, Response, StatusCode, request::Parts},
};
use gobby_core::{
    admission::{Caller, Refusal},
    family::{
        FamilyContext,
        lifecycle::{Activation, HookError, StopFailure, StopMode},
    },
    route_family::{BoxFut, Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim, RouteFamily},
};
use serde_json::{Value, json};
use std::{net::SocketAddr, sync::Mutex};
use tokio::task::JoinHandle;
use uuid::Uuid;

const CLAIMS: &[RouteClaim] = &[
    read_claim(checkout_queries::WORKTREES, PeerRule::Any),
    read_claim(checkout_queries::WORKTREE_STATS, PeerRule::Any),
    read_claim(checkout_queries::OPERATOR_WORKTREES, PeerRule::LoopbackOnly),
    read_claim(
        checkout_queries::OPERATOR_CLAIM_SESSION,
        PeerRule::LoopbackOnly,
    ),
    read_claim(checkout_queries::CLONES, PeerRule::Any),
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

const fn read_claim(path: &'static str, peer: PeerRule) -> RouteClaim {
    RouteClaim {
        method: Some(Method::GET),
        path: PathMatch::Exact(path),
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer,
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
        self.recovery = Some(batch.schedule(&self.context));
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
const OPERATOR_RUNS: &str = "/api/agents/operator/runs";
const OPERATOR_RUN_DETAIL: &str = "/api/agents/operator/run-detail";
const OPERATOR_RUN_STATS: &str = "/api/agents/operator/run-stats";
const OPERATOR_STEPS: &str = "/api/agents/operator/steps";
const OPERATOR_CHECK: &str = "/api/agents/operator/check";
const CLEANUP_PREVIEW: &str = "/api/agents/operator/cleanup-preview";
const SPAWN: &str = "/api/agents/spawn";
const SPAWN_BATCH: &str = "/api/agents/spawn/batch";
const SPAWN_PREVIEW: &str = "/api/agents/spawn/prompt-preview";

#[derive(Clone, Copy)]
pub enum SpawnRoute {
    Single,
    Batch,
    Preview,
}

impl SpawnRoute {
    fn for_path(path: &str) -> Option<Self> {
        match path {
            SPAWN => Some(Self::Single),
            SPAWN_BATCH => Some(Self::Batch),
            SPAWN_PREVIEW => Some(Self::Preview),
            _ => None,
        }
    }
}

/// Dispatch into the daemon that owns the native spawn host.
pub struct SpawnHttpHandler(
    pub for<'a> fn(&'a FamilyContext, SpawnRoute, Request<Body>) -> BoxFut<'a, Response<Body>>,
);

const fn spawn_claim(path: &'static str) -> RouteClaim {
    RouteClaim {
        method: Some(Method::POST),
        path: PathMatch::Exact(path),
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    }
}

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
    crate::run_detail_route::DETAIL,
    crate::run_detail_route::NAME,
    spawn_claim(SPAWN),
    spawn_claim(SPAWN_BATCH),
    spawn_claim(SPAWN_PREVIEW),
    agent_mutation_routes::CLAIM,
    agent_mutation_routes::CLEANUP_CLAIM,
    read_claim(OPERATOR_RUNS, PeerRule::Any),
    read_claim(OPERATOR_RUN_DETAIL, PeerRule::Any),
    read_claim(OPERATOR_RUN_STATS, PeerRule::Any),
    read_claim(OPERATOR_STEPS, PeerRule::Any),
    read_claim(OPERATOR_CHECK, PeerRule::Any),
    read_claim(CLEANUP_PREVIEW, PeerRule::Any),
];

/// The agents family, registered and left with Python by default.
///
/// Its run-list and spawn claims serve only under a Native route.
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
            let (parts, body) = request.into_parts();
            let caller =
                agent_http_admission_class(&parts).map_err(|refusal| refusal.into_response())?;
            let path = parts.uri.path();
            if matches!(
                path,
                OPERATOR_RUNS
                    | OPERATOR_RUN_DETAIL
                    | OPERATOR_RUN_STATS
                    | OPERATOR_STEPS
                    | OPERATOR_CHECK
                    | CLEANUP_PREVIEW
            ) && !matches!(caller, Caller::ApiKey { .. } | Caller::BreakGlass)
            {
                return Err(
                    Refusal::new(StatusCode::FORBIDDEN, Some("operator_required")).into_response(),
                );
            }
            let ctx = self
                .context
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let Some(ctx) = ctx else {
                return Err(response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({"detail": "hub unavailable"}),
                ));
            };
            if let Some(route) = SpawnRoute::for_path(parts.uri.path()) {
                let Some(handler) = ctx.extension::<SpawnHttpHandler>() else {
                    return Err(response(
                        StatusCode::SERVICE_UNAVAILABLE,
                        json!({"detail": "hub unavailable"}),
                    ));
                };
                return Err((handler.0)(&ctx, route, Request::from_parts(parts, body)).await);
            }
            if let Some(run_id) = agent_mutation_routes::run_ref(parts.uri.path()) {
                return Err(agent_mutation_routes::serve(&ctx, caller, run_id).await);
            }
            if parts.uri.path() == agent_mutation_routes::CLEANUP_PATH {
                return Err(
                    agent_mutation_routes::cleanup(&ctx, Request::from_parts(parts, body)).await,
                );
            }
            let Some(pool) = ctx.serve_pool() else {
                return Err(response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({"detail": "hub unavailable"}),
                ));
            };
            if let Some(route) = crate::run_detail_route::RunRoute::from_path(path) {
                return Err(route.serve(&pool, ctx.home()).await);
            }
            Err(match path {
                RUNNING_LIST => list_running(&pool, ctx.home()).await,
                OPERATOR_RUNS => {
                    operator_run_reads::list(&pool, ctx.home(), parts.uri.query()).await
                }
                OPERATOR_RUN_DETAIL => {
                    operator_run_reads::detail(&pool, ctx.home(), parts.uri.query()).await
                }
                OPERATOR_RUN_STATS => operator_run_reads::stats(&pool, parts.uri.query()).await,
                OPERATOR_STEPS => operator_run_reads::steps(&pool, parts.uri.query()).await,
                OPERATOR_CHECK => operator_run_reads::check(&pool, parts.uri.query()).await,
                CLEANUP_PREVIEW => cleanup_preview(&pool, parts.uri.query()).await,
                _ => list_runs(&pool, ctx.home(), parts.uri.query()).await,
            })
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
            let kinds: &[_] = match ctx.extension::<WorktreeRecoverySlot>() {
                Some(_) => &[CheckoutKind::Clone],
                None => &[CheckoutKind::Worktree, CheckoutKind::Clone],
            };
            let batch = match RecoveryBatch::capture(ctx, kinds).await {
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
    let (kind, id) = if path != checkout_queries::OPERATOR_WORKTREES
        && let Some(id) = path.strip_prefix("/api/source-control/worktrees/")
    {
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
