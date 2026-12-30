//! Dormant HTTP adapter for the existing pipeline run control and execution store.

use std::borrow::Cow;
use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, FromRequest};
use axum::http::request::Parts;
use axum::http::{Method, Request, Response, StatusCode};
use gobby_core::admission::{self, Admission, BrowserScope, Caller, ObjectScope, Refusal};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::mcp::LauncherScope;
use gobby_core::postgres_pool::{FenceCapture, Pool, TransactionError};
use gobby_core::route_family::{
    BoxFut, Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim, RouteFamily,
};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::executions::{
    ExecutionFilter, ExecutionSearch, ExecutionStatus, ExecutionStore, PipelineExecution,
    StepExecution,
};
use crate::executor::{ExecError, token_refused};
use crate::runs::{RunControl, RunRequest, RunStartError};

use super::{Error, Fields, admit, dump_json, is_json, iso, query_bool, query_pairs, respond};

pub const ROOT: &str = "/api/pipelines";
const PREFIX: &str = "/api/pipelines/";
// Explicit D124 budget for the JSON body of POST /api/pipelines/run.
const RUN_BODY_LIMIT: usize = 16 * 1024 * 1024;

static CLAIMS: [RouteClaim; 6] = execution_claims();

pub const fn execution_claims() -> [RouteClaim; 6] {
    [
        claim(Method::GET, PathMatch::Exact("/api/pipelines/executions")),
        claim(
            Method::GET,
            PathMatch::Exact("/api/pipelines/executions/search"),
        ),
        claim(Method::GET, PathMatch::Template("/api/pipelines/{}")),
        claim(Method::POST, PathMatch::Exact("/api/pipelines/run")),
        claim(
            Method::POST,
            PathMatch::Template("/api/pipelines/approve/{}"),
        ),
        claim(
            Method::POST,
            PathMatch::Template("/api/pipelines/reject/{}"),
        ),
    ]
}

const fn claim(method: Method, path: PathMatch) -> RouteClaim {
    RouteClaim {
        method: Some(method),
        path,
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    }
}

/// Native execution HTTP routes bound to the same control used by the other adapters.
#[derive(Clone)]
pub struct PipelineExecutions {
    pool: Arc<Pool>,
    control: Arc<RunControl>,
}

impl PipelineExecutions {
    pub fn new(pool: Arc<Pool>, control: Arc<RunControl>) -> Self {
        Self { pool, control }
    }

    pub async fn answer(&self, request: Request<Body>) -> Response<Body> {
        match self.execute(request).await {
            Ok(response) => response,
            Err(error) => error.into_response(),
        }
    }

    async fn execute(&self, request: Request<Body>) -> Result<Response<Body>, Error> {
        let (parts, body) = request.into_parts();
        let route = route(&parts.method, parts.uri.path())
            .ok_or_else(|| Error::detail(StatusCode::NOT_FOUND, "Not Found"))?;
        let caller = authorize(&parts, &route)?;
        match route {
            Route::List | Route::Search | Route::Detail(_) => {
                self.read(route, &parts, caller).await
            }
            Route::Run => {
                let launcher = launcher(caller);
                let (request, background) =
                    run_request(Request::from_parts(parts, body), launcher).await?;
                self.owned(move |control| async move {
                    if background {
                        let name = request.name.clone();
                        let id = control.run_background(request).await.map_err(start_error)?;
                        Ok(run_reply(StatusCode::ACCEPTED, id, name, "running"))
                    } else {
                        let result = control.run_foreground(request).await.map_err(start_error)?;
                        execution_reply(result)
                    }
                })
                .await
            }
            Route::Decision { token, approve } => {
                let token = token.to_owned();
                let launcher = launcher(caller);
                self.owned(move |control| async move {
                    let result = if approve {
                        control.approve(&token, Some("operator"), launcher).await
                    } else {
                        control.reject(&token, "operator").await
                    };
                    match result {
                        Err(ExecError::Store(error))
                            if approve
                                && crate::executions::launch_scope::is_unavailable(&error) =>
                        {
                            use crate::executions::launch_scope::{CODE, MESSAGE};
                            Ok(respond(
                                StatusCode::CONFLICT,
                                &json!({"code": CODE, "detail": MESSAGE}),
                            ))
                        }
                        Err(error @ ExecError::Invalid(_))
                            if error.to_string() == token_refused(&token).to_string() =>
                        {
                            Err(Error::detail(
                                StatusCode::NOT_FOUND,
                                if approve {
                                    "Invalid approval token"
                                } else {
                                    "Invalid rejection token"
                                },
                            ))
                        }
                        Err(ExecError::Invalid(_)) if approve => Err(Error::detail(
                            StatusCode::CONFLICT,
                            "Approval is no longer waiting",
                        )),
                        Ok(run) if approve && run.status == ExecutionStatus::Failed => {
                            Err(Error::internal())
                        }
                        result => execution_reply(result),
                    }
                })
                .await
            }
        }
    }

    // The request can disappear while the execution row is being created or while a
    // decision is being persisted. The task keeps the captured lease and drives the
    // whole mutation through dispatch even after the response future is dropped.
    async fn owned<F, Fut>(&self, operation: F) -> Result<Response<Body>, Error>
    where
        F: FnOnce(Arc<RunControl>) -> Fut,
        Fut: Future<Output = Result<Response<Body>, Error>> + Send + 'static,
    {
        let work = operation(Arc::clone(&self.control));
        let fence =
            FenceCapture::current_for(&self.pool).unwrap_or_else(|| self.pool.capture_fence());
        tokio::spawn(fence.scope(work))
            .await
            .map_err(|_| Error::internal())?
    }

    async fn read(
        &self,
        route: Route<'_>,
        parts: &Parts,
        caller: &Caller,
    ) -> Result<Response<Body>, Error> {
        admit(parts)?;
        let query: Query<'_> = query_pairs(parts).collect();
        let project = match caller {
            Caller::BrowserConfined(confinement) => {
                Some(Uuid::parse_str(&confinement.project_id).map_err(|_| forbidden())?)
            }
            _ if matches!(route, Route::Detail(_)) => None,
            _ => query_uuid(&query, "project_id")?,
        };
        let store = ExecutionStore::new(Arc::clone(&self.pool), project);
        let internal = |_| Error::internal();
        let value = match route {
            Route::Detail(raw) => {
                let missing = || {
                    Error::detail(
                        StatusCode::NOT_FOUND,
                        format!("Execution '{raw}' not found"),
                    )
                };
                let id = Uuid::parse_str(raw).map_err(|_| missing())?;
                let run = store
                    .get_execution(id)
                    .await
                    .map_err(internal)?
                    .ok_or_else(missing)?;
                self.rows(&store, vec![run])
                    .await?
                    .pop()
                    .ok_or_else(Error::internal)?
            }
            Route::List => {
                let (limit, offset) = page(&query, 50)?;
                let status = status(&query)?;
                let filter = ExecutionFilter {
                    pipeline_name: query_value(&query, "pipeline_name"),
                    session_id: query_uuid(&query, "session_id")?,
                    parent_execution_id: query_uuid(&query, "parent_execution_id")?,
                };
                let (runs, metrics) = tokio::try_join!(
                    store.list_executions(status, filter, limit, offset),
                    store.execution_metrics(status, filter),
                )
                .map_err(internal)?;
                json!({"executions": self.rows(&store, runs).await?, "total": metrics.total,
                    "status_summary": metrics.summary, "limit": limit, "offset": offset})
            }
            Route::Search => {
                let (limit, offset) = page(&query, 20)?;
                let raw = query_value(&query, "q").ok_or_else(|| {
                    Error::issue(
                        "missing",
                        json!(["query", "q"]),
                        "Field required",
                        Value::Null,
                    )
                })?;
                let search = ExecutionSearch {
                    query: raw.trim(),
                    status: status(&query)?,
                    search_errors: query_bool(&query, "search_errors")?.unwrap_or(true),
                    search_outputs: query_bool(&query, "search_outputs")?.unwrap_or(false),
                };
                if search.query.is_empty() {
                    return Err(Error::detail(
                        StatusCode::BAD_REQUEST,
                        "Query parameter 'q' is required",
                    ));
                }
                let (runs, total) = tokio::try_join!(
                    store.search_executions(search, limit, offset),
                    store.count_search_executions(search),
                )
                .map_err(internal)?;
                let rows: Vec<_> = runs.iter().map(run_summary).collect();
                json!({"executions": rows, "total": total, "limit": limit, "offset": offset, "query": search.query})
            }
            Route::Run | Route::Decision { .. } => return Err(Error::internal()),
        };
        Ok(respond(StatusCode::OK, &value))
    }

    async fn rows(
        &self,
        store: &ExecutionStore,
        runs: Vec<PipelineExecution>,
    ) -> Result<Vec<Value>, Error> {
        let ids: Vec<_> = runs.iter().map(|run| run.id).collect();
        let (steps, mut cron) =
            tokio::join!(store.get_steps_for_executions(&ids), self.cron_info(&ids));
        let mut steps: HashMap<_, _> = steps.map_err(|_| Error::internal())?.into_iter().collect();
        Ok(runs
            .iter()
            .map(|run| {
                let steps = steps.remove(&run.id).unwrap_or_default();
                let mut row = run_summary(run);
                row.extend([
                    (
                        "inputs_json".into(),
                        json!(run.inputs_json.as_ref().map(dump_json)),
                    ),
                    (
                        "outputs_json".into(),
                        json!(run.outputs_json.as_ref().map(dump_json)),
                    ),
                    (
                        "definition_json".into(),
                        json!(run.definition_json.as_ref().map(dump_json)),
                    ),
                    ("parent_execution_id".into(), json!(run.parent_execution_id)),
                    (
                        "steps".into(),
                        json!(steps.iter().map(step_summary).collect::<Vec<_>>()),
                    ),
                ]);
                if let Some((name, id, expression)) = cron.remove(&run.id) {
                    row.extend([
                        ("cron_job_name".into(), json!(name)),
                        ("cron_job_id".into(), json!(id)),
                        ("cron_expr".into(), json!(expression)),
                    ]);
                }
                Value::Object(row)
            })
            .collect())
    }

    async fn cron_info(&self, ids: &[Uuid]) -> HashMap<Uuid, (String, Uuid, Option<String>)> {
        if ids.is_empty() {
            return HashMap::new();
        }
        let result: Result<_, TransactionError> = self
            .pool
            .transaction(None, async |tx| {
                let rows = tx
                    .query(
                        "SELECT cr.pipeline_execution_id, cj.name, cj.id, cj.cron_expr
                 FROM cron_runs cr
                 JOIN pipeline_executions pe ON pe.id = cr.pipeline_execution_id
                 JOIN cron_jobs cj ON cj.id = cr.cron_job_id AND cj.project_id = pe.project_id
                 WHERE cr.pipeline_execution_id = ANY($1::uuid[])",
                        &[&ids],
                    )
                    .await?;
                let mut info = HashMap::new();
                for row in rows {
                    info.insert(
                        row.try_get(0)?,
                        (row.try_get(1)?, row.try_get(2)?, row.try_get(3)?),
                    );
                }
                Ok(info)
            })
            .await;
        // Cron metadata is best effort in the Python surface as well.
        result.unwrap_or_default()
    }
}

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for PipelineExecutions {
    fn name(&self) -> &'static str {
        "pipeline_executions"
    }
    fn prefixes(&self) -> &'static [&'static str] {
        &[ROOT]
    }
    fn router(&self) -> Router<S> {
        Router::new()
    }
    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Proxy
    }
    fn claims(&self, parts: &Parts) -> bool {
        claims(&parts.method, parts.uri.path())
    }
    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        Some(self)
    }
    fn route_claims(&self) -> &'static [RouteClaim] {
        &CLAIMS
    }

    fn serve_claim<'a>(
        &'a self,
        _state: &'a S,
        _peer: SocketAddr,
        request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        Box::pin(async move {
            if claims(request.method(), request.uri().path()) {
                Err(self.answer(request).await)
            } else {
                Ok(request)
            }
        })
    }
}

impl BrowserScope for PipelineExecutions {
    fn object_scope(&self, method: &Method, path: &str) -> Option<ObjectScope> {
        object_scope(method, path)
    }
}

pub fn claims(method: &Method, path: &str) -> bool {
    route(method, path).is_some()
}

pub fn object_scope(method: &Method, path: &str) -> Option<ObjectScope> {
    route(method, path).map(|route| match route {
        Route::List | Route::Search => ObjectScope::ProjectSelector,
        Route::Detail(_) => ObjectScope::Object {
            kind: "pipeline_execution",
        },
        Route::Run | Route::Decision { .. } => ObjectScope::Refuse,
    })
}

enum Route<'a> {
    List,
    Search,
    Detail(&'a str),
    Run,
    Decision { token: &'a str, approve: bool },
}

fn route<'a>(method: &Method, path: &'a str) -> Option<Route<'a>> {
    let suffix = path.strip_prefix(PREFIX)?;
    match (method, suffix) {
        (&Method::GET, "executions") => Some(Route::List),
        (&Method::GET, "executions/search") => Some(Route::Search),
        (&Method::GET, id) if id != "definitions" && !id.is_empty() && !id.contains('/') => {
            Some(Route::Detail(id))
        }
        (&Method::POST, "run") => Some(Route::Run),
        (&Method::POST, raw) => {
            let (action, token) = raw.split_once('/')?;
            if token.is_empty() || token.contains('/') {
                return None;
            }
            match action {
                "approve" => Some(Route::Decision {
                    token,
                    approve: true,
                }),
                "reject" => Some(Route::Decision {
                    token,
                    approve: false,
                }),
                _ => None,
            }
        }
        _ => None,
    }
}

fn authorize<'a>(parts: &'a Parts, route: &Route<'_>) -> Result<&'a Caller, Error> {
    match admission::of(parts) {
        Admission::Admitted(
            caller @ (Caller::Browser { .. } | Caller::ApiKey { .. } | Caller::BreakGlass),
        ) => Ok(caller),
        Admission::Admitted(caller @ Caller::BrowserConfined(_)) => {
            if matches!(route, Route::Run | Route::Decision { .. }) {
                return Err(forbidden());
            }
            Ok(caller)
        }
        Admission::Admitted(Caller::AgentRenewal(_)) => Err(Error::Admission(Refusal::new(
            StatusCode::UNAUTHORIZED,
            Some("capability_expired"),
        ))),
        Admission::Admitted(_) => Err(Error::Admission(Refusal::new(
            StatusCode::UNAUTHORIZED,
            Some("route_not_permitted"),
        ))),
        Admission::Unauthenticated => Err(Error::Admission(Refusal::new(
            StatusCode::UNAUTHORIZED,
            Some("missing_auth"),
        ))),
        Admission::Rejected(refusal) => Err(Error::Admission(refusal.clone())),
    }
}

fn forbidden() -> Error {
    Error::Admission(Refusal::new(
        StatusCode::FORBIDDEN,
        Some("browser_authority_refused"),
    ))
}

fn launcher(caller: &Caller) -> LauncherScope {
    match Caller::daemon_owned(Some(caller), None, None) {
        Caller::DaemonOwned { launcher, .. } => launcher,
        _ => unreachable!("daemon_owned always returns a daemon-owned caller"),
    }
}

type Query<'a> = HashMap<Cow<'a, str>, Cow<'a, str>>;

fn query_value<'a>(query: &'a Query<'_>, key: &str) -> Option<&'a str> {
    query.get(key).map(Cow::as_ref)
}

fn query_uuid(query: &Query<'_>, key: &str) -> Result<Option<Uuid>, Error> {
    query_value(query, key)
        .filter(|raw| !raw.is_empty())
        .map(|raw| {
            Uuid::parse_str(raw)
                .map_err(|_| Error::detail(StatusCode::BAD_REQUEST, format!("Invalid {key}")))
        })
        .transpose()
}

fn status(query: &Query<'_>) -> Result<Option<ExecutionStatus>, Error> {
    query_value(query, "status")
        .filter(|raw| !raw.is_empty())
        .map(|raw| {
            ExecutionStatus::from_stored(raw).ok_or_else(|| {
                Error::detail(StatusCode::BAD_REQUEST, format!("Invalid status: {raw}"))
            })
        })
        .transpose()
}

fn page(query: &Query<'_>, default_limit: i64) -> Result<(i64, i64), Error> {
    let number = |key: &str, default, range: std::ops::RangeInclusive<i64>| {
        let Some(raw) = query_value(query, key) else {
            return Ok(default);
        };
        let value: i64 = raw.trim().parse().map_err(|_| {
            Error::issue(
                "int_parsing",
                json!(["query", key]),
                "Input should be a valid integer, unable to parse string as an integer",
                json!(raw),
            )
        })?;
        if range.contains(&value) {
            return Ok(value);
        }
        let (kind, relation, bound, context) = match (key, value < *range.start()) {
            ("offset", _) => ("greater_than_equal", "greater than or equal to", 0, "ge"),
            (_, true) => ("greater_than", "greater than", 0, "gt"),
            (_, false) => ("less_than_equal", "less than or equal to", 200, "le"),
        };
        Err(Error::Detail(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!([{
                "type": kind, "loc": ["query", key], "msg": format!("Input should be {relation} {bound}"),
                "input": raw, "ctx": { (context): bound },
            }]),
        ))
    };
    Ok((
        number("limit", default_limit, 1..=200)?,
        number("offset", 0, 0..=i64::MAX)?,
    ))
}

async fn run_request(
    mut request: Request<Body>,
    launcher: LauncherScope,
) -> Result<(RunRequest, bool), Error> {
    let json_body = is_json(request.headers());
    DefaultBodyLimit::max(RUN_BODY_LIMIT).apply(&mut request);
    let bytes = Bytes::from_request(request, &()).await.map_err(|error| {
        if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
            Error::detail(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large")
        } else {
            Error::detail(
                StatusCode::BAD_REQUEST,
                "There was an error parsing the body",
            )
        }
    })?;
    let fields = Fields::parse(&bytes, json_body)?;
    let name = fields.required_text("name")?.to_owned();
    let project = fields
        .text("project_id", true)?
        .filter(|raw| !raw.is_empty())
        .ok_or_else(|| {
            Error::detail(
                StatusCode::BAD_REQUEST,
                "project_id required for pipeline execution",
            )
        })?;
    let project_id = Uuid::parse_str(project)
        .map_err(|_| Error::detail(StatusCode::BAD_REQUEST, "Invalid project_id"))?;
    let background = fields.boolean("background", false)?.unwrap_or(false);
    let mut values = fields.0;
    let inputs = match values.remove("inputs") {
        None => Map::new(),
        Some(Value::Object(inputs)) => inputs,
        Some(value) => {
            return Err(Error::issue(
                "dict_type",
                json!(["body", "inputs"]),
                "Input should be a valid dictionary",
                value,
            ));
        }
    };
    Ok((
        RunRequest {
            name,
            project_id,
            inputs,
            session_id: None,
            continuation_prompt: None,
            launcher,
        },
        background,
    ))
}

fn start_error(error: RunStartError) -> Error {
    let status = match error {
        RunStartError::Missing(_) => StatusCode::NOT_FOUND,
        RunStartError::Disabled(_) => StatusCode::CONFLICT,
        RunStartError::Inputs(_) => StatusCode::UNPROCESSABLE_ENTITY,
        RunStartError::Definition { .. } | RunStartError::Storage(_) => return Error::internal(),
    };
    Error::detail(status, error.to_string())
}

fn execution_reply(result: Result<PipelineExecution, ExecError>) -> Result<Response<Body>, Error> {
    match result {
        Ok(run) => Ok(run_reply(
            StatusCode::OK,
            run.id,
            run.pipeline_name,
            run.status.as_str(),
        )),
        Err(ExecError::ApprovalRequired(gate)) => Ok(respond(
            StatusCode::ACCEPTED,
            &json!({
                "status": "waiting_approval", "execution_id": gate.execution_id, "step_id": gate.step_id,
                "token": gate.token, "message": gate.message,
            }),
        )),
        Err(ExecError::StepFailed(error) | ExecError::StepRefusal(error)) => {
            Err(Error::detail(StatusCode::UNPROCESSABLE_ENTITY, error))
        }
        Err(_) => Err(Error::internal()),
    }
}

fn run_reply(status: StatusCode, id: Uuid, name: String, state: &str) -> Response<Body> {
    respond(
        status,
        &json!({"status": state, "execution_id": id, "pipeline_name": name}),
    )
}

fn run_summary(run: &PipelineExecution) -> Map<String, Value> {
    Map::from_iter([
        ("id".into(), json!(run.id)),
        ("pipeline_name".into(), json!(run.pipeline_name)),
        ("project_id".into(), json!(run.project_id)),
        ("status".into(), json!(run.status.as_str())),
        ("created_at".into(), json!(iso(run.created_at))),
        ("updated_at".into(), json!(iso(run.updated_at))),
        ("completed_at".into(), json!(run.completed_at.map(iso))),
    ])
}

fn step_summary(step: &StepExecution) -> Value {
    json!({"id": step.id, "step_id": step.step_id, "status": step.status.as_str(),
        "started_at": step.started_at.map(iso), "completed_at": step.completed_at.map(iso),
        "output_json": step.output_json.as_ref().map(dump_json), "error": step.error})
}
