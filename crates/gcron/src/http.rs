use std::borrow::Cow;
use std::collections::HashMap;

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::header::{ALLOW, CONTENT_TYPE, RETRY_AFTER};
use axum::http::request::Parts;
use axum::http::{HeaderValue, Method, Response, StatusCode as Status};
use axum::routing::{any, get};
use chrono::Utc;
use gobby_core::admission::{self, Admission, Caller, Refusal};
use gobby_core::domain_error::{DomainError, DomainErrorClass as Class, http};
use gobby_core::postgres_pool::{FenceCapture, Pool};
use serde_json::{Value, json};
use tokio_postgres::Client;
use uuid::Uuid;

use crate::family::CronFamily;
use crate::http_output;
use crate::jobs::{JobPatch, Jobs};
use crate::model::{ActionType, CronJob, RunStatus};
use crate::runs::Runs;
use crate::scheduler::RECONCILIATION_PENDING;

#[path = "http_reads.rs"]
mod reads;
#[path = "http_writes.rs"]
mod writes;

pub(crate) use reads::job_value;
use reads::{job_reply, list_jobs, lookup_job};
pub use writes::ProjectContext;
use writes::{body_object, create, mutation_error, patch_fields, run_job};

#[derive(Clone, Copy)]
pub(crate) enum Route<'a> {
    ListJobs,
    Create,
    GetJob(&'a str),
    Patch(&'a str),
    Delete(&'a str),
    Toggle(&'a str),
    Run(&'a str),
    ListRuns(&'a str),
    GetRun(&'a str),
    Output(&'a str),
}

impl<'a> Route<'a> {
    pub(crate) fn of(parts: &'a Parts) -> Option<Self> {
        Self::matches(&parts.method, parts.uri.path())
    }

    pub(crate) fn matches(method: &Method, path: &'a str) -> Option<Self> {
        let path = path.strip_prefix("/api/cron/")?;
        let mut segments = path.split('/');
        let scope = segments.next()?;
        let id = segments.next();
        let suffix = segments.next();
        if id == Some("") || segments.next().is_some() {
            return None;
        }
        match (method, scope, id, suffix) {
            (&Method::GET | &Method::HEAD, "jobs", None, None) => Some(Self::ListJobs),
            (&Method::POST, "jobs", None, None) => Some(Self::Create),
            (&Method::GET | &Method::HEAD, "jobs", Some(id), None) => Some(Self::GetJob(id)),
            (&Method::PATCH, "jobs", Some(id), None) => Some(Self::Patch(id)),
            (&Method::DELETE, "jobs", Some(id), None) => Some(Self::Delete(id)),
            (&Method::POST, "jobs", Some(id), Some("toggle")) => Some(Self::Toggle(id)),
            (&Method::POST, "jobs", Some(id), Some("run")) => Some(Self::Run(id)),
            (&Method::GET | &Method::HEAD, "jobs", Some(id), Some("runs")) => {
                Some(Self::ListRuns(id))
            }
            (&Method::GET | &Method::HEAD, "runs", Some(id), None) => Some(Self::GetRun(id)),
            (&Method::GET | &Method::HEAD, "runs", Some(id), Some("output")) => {
                Some(Self::Output(id))
            }
            _ => None,
        }
    }

    fn is_write(self) -> bool {
        matches!(
            self,
            Self::Create | Self::Patch(_) | Self::Delete(_) | Self::Toggle(_) | Self::Run(_)
        )
    }
}

pub(crate) fn router<S: Clone + Send + Sync + 'static>(family: CronFamily) -> Router<S> {
    let protected_family = family.clone();
    let handler = any(move |request: Request| {
        let family = family.clone();
        async move { serve(&family, request).await }
    });
    Router::new()
        .route(
            PROTECTED_RUNS,
            get(move |request: Request| {
                let family = protected_family.clone();
                async move { protected_runs(&family, request).await }
            }),
        )
        .route("/api/cron/jobs", handler.clone())
        .route("/api/cron/jobs/{id}", handler.clone())
        .route("/api/cron/jobs/{id}/toggle", handler.clone())
        .route("/api/cron/jobs/{id}/run", handler.clone())
        .route("/api/cron/jobs/{id}/runs", handler.clone())
        .route("/api/cron/runs/{id}", handler.clone())
        .route("/api/cron/runs/{id}/output", handler)
}

pub(crate) const PROTECTED_RUNS: &str = "/api/admin/cron/protected-runs";

async fn protected_runs(family: &CronFamily, request: Request) -> Response<Body> {
    let (parts, _) = request.into_parts();
    match admission::of(&parts) {
        Admission::Rejected(refusal) => return refusal.clone().into_response(),
        Admission::Unauthenticated => {
            return Refusal::new(Status::UNAUTHORIZED, Some("missing_auth")).into_response();
        }
        Admission::Admitted(
            Caller::ApiKey { .. } | Caller::BreakGlass | Caller::Browser { .. },
        ) => {}
        Admission::Admitted(Caller::AgentRenewal(_)) => {
            return Refusal::new(Status::UNAUTHORIZED, Some("capability_expired")).into_response();
        }
        Admission::Admitted(Caller::RuntimeGrant(_)) => {
            return Refusal::new(Status::UNAUTHORIZED, Some("route_not_permitted")).into_response();
        }
        Admission::Admitted(
            Caller::BrowserConfined(_)
            | Caller::Agent(_)
            | Caller::Internal { .. }
            | Caller::DaemonOwned { .. },
        ) => return Refusal::new(Status::FORBIDDEN, None).into_response(),
    }
    let Some(service) = family.protected() else {
        return json_response(
            Status::SERVICE_UNAVAILABLE,
            json!({"detail": "runner unavailable"}),
        );
    };
    match service.list().await {
        Ok(runs) => json_response(Status::OK, json!({"runs": runs})),
        Err(error) => {
            tracing::warn!(%error, "protected Cron runs unavailable");
            json_response(
                Status::SERVICE_UNAVAILABLE,
                json!({"detail": "runner unavailable"}),
            )
        }
    }
}

pub(crate) type Rejection = (Status, Value);
type Reply<T = Value> = Result<T, Rejection>;
type Query<'a> = HashMap<Cow<'a, str>, Cow<'a, str>>;

async fn serve(family: &CronFamily, request: Request) -> Response<Body> {
    let (parts, body) = request.into_parts();
    let path = decoded_path(&parts);
    let Some(route) = Route::matches(&parts.method, &path) else {
        return Refusal::not_found().into_response();
    };
    let caller = match admission::of(&parts) {
        Admission::Rejected(refusal) => return refusal.clone().into_response(),
        Admission::Unauthenticated => {
            return Refusal::new(Status::UNAUTHORIZED, Some("missing_auth")).into_response();
        }
        Admission::Admitted(caller) => caller,
    };
    let project = match caller_scope(caller, route.is_write()) {
        Ok(scope) => scope,
        Err(refusal) => return refusal.into_response(),
    };
    if parts.method == Method::HEAD && !matches!(route, Route::Output(_)) {
        let mut response = json_response(
            Status::METHOD_NOT_ALLOWED,
            json!({"detail": "Method Not Allowed"}),
        );
        response
            .headers_mut()
            .insert(ALLOW, HeaderValue::from_static("GET"));
        *response.body_mut() = Body::empty();
        return response;
    }
    let mut response = match dispatch(family, route, project, &parts, body).await {
        Ok(response) => response,
        Err((status, body)) => {
            let retry = body["detail"]["code"] == RECONCILIATION_PENDING;
            let mut response = json_response(status, body);
            if retry {
                response
                    .headers_mut()
                    .insert(RETRY_AFTER, HeaderValue::from_static("5"));
            }
            response
        }
    };
    if parts.method == Method::HEAD {
        *response.body_mut() = Body::empty();
    }
    response
}

pub(crate) fn decoded_path(parts: &Parts) -> Cow<'_, str> {
    // The front door spells decoded paths as valid URIs before routing. Read
    // that spelling once so encoded selector characters keep their value.
    percent_encoding::percent_decode_str(parts.uri.path()).decode_utf8_lossy()
}

fn caller_scope(caller: &Caller, write: bool) -> Result<Option<Uuid>, Refusal> {
    match caller {
        Caller::BrowserConfined(_) if write => Err(Refusal::new(Status::FORBIDDEN, None)),
        Caller::BrowserConfined(confinement) => Uuid::parse_str(&confinement.project_id)
            .map(Some)
            .map_err(|_| Refusal::not_found()),
        Caller::Agent(claims) if !write => Uuid::parse_str(&claims.project_id)
            .map(Some)
            .map_err(|_| Refusal::not_found()),
        Caller::Agent(_) => Err(Refusal::new(Status::FORBIDDEN, None)),
        Caller::AgentRenewal(_) => Err(Refusal::new(
            Status::UNAUTHORIZED,
            Some("capability_expired"),
        )),
        Caller::RuntimeGrant(_) => Err(Refusal::new(
            Status::UNAUTHORIZED,
            Some("route_not_permitted"),
        )),
        Caller::Internal {
            on_behalf: Some(caller),
            ..
        } => caller_scope(caller, write),
        Caller::ApiKey { .. }
        | Caller::BreakGlass
        | Caller::Browser { .. }
        | Caller::Internal {
            on_behalf: None, ..
        }
        | Caller::DaemonOwned { .. } => Ok(None),
    }
}

async fn dispatch(
    family: &CronFamily,
    route: Route<'_>,
    scope: Option<Uuid>,
    parts: &Parts,
    body: Body,
) -> Reply<Response<Body>> {
    if matches!(route, Route::Run(_)) && family.manual().is_none() {
        return Err(coded(
            Status::SERVICE_UNAVAILABLE,
            "cron_scheduler_unavailable",
            "Cron scheduler is not available",
        ));
    }
    let pool = family.pool().ok_or_else(http::python::hub_unavailable)?;
    let work = dispatch_with_pool(family, pool, route, scope, parts, body);
    if route.is_write() {
        let capture = FenceCapture::current().unwrap_or_else(|| pool.capture_fence());
        capture.scope(work).await
    } else {
        work.await
    }
}

async fn dispatch_with_pool(
    family: &CronFamily,
    pool: &Pool,
    route: Route<'_>,
    scope: Option<Uuid>,
    parts: &Parts,
    body: Body,
) -> Reply<Response<Body>> {
    let fields = match route {
        Route::Create => {
            let fields = body_object(body).await?;
            return create(pool, scope, &fields, parts)
                .await
                .map(|payload| json_response(Status::OK, payload));
        }
        Route::Patch(_) => patch_fields(body_object(body).await?)?,
        _ => Default::default(),
    };
    let db = pool
        .get()
        .await
        .map_err(|_| http::python::hub_unavailable())?;
    let query: Query<'_> = parts.uri.query().map_or_else(HashMap::new, |query| {
        form_urlencoded::parse(query.as_bytes()).collect()
    });
    let payload = match route {
        Route::ListJobs => list_jobs(&db, scope, &query).await?,
        Route::Create => unreachable!("create dispatched before the read checkout"),
        Route::GetJob(selector) => {
            let job = lookup_job(&db, scope, selector).await?;
            job_reply(&db, job).await?
        }
        Route::Patch(selector) => {
            let (id, project) = job_key(&db, scope, selector).await?;
            let nulls: Vec<_> = fields
                .iter()
                .filter(|(_, value)| value.is_null())
                .map(|(field, _)| field.clone())
                .collect();
            drop(db);
            let job = Jobs::patch(pool, project, id, JobPatch(fields), Utc::now())
                .await
                .map_err(|error| mutation_error(&error, selector, &nulls))?;
            written_job_reply(pool, job).await?
        }
        Route::Delete(selector) => {
            let (id, project) = job_key(&db, scope, selector).await?;
            drop(db);
            if !Jobs::delete(pool, project, id, family.files())
                .await
                .map_err(|error| mutation_error(&error, selector, &[]))?
            {
                return Err(not_found("job", selector));
            }
            json!({"status": "success"})
        }
        Route::Toggle(selector) => {
            let (id, project) = job_key(&db, scope, selector).await?;
            drop(db);
            let job = Jobs::toggle(pool, project, id, Utc::now())
                .await
                .map_err(|error| mutation_error(&error, selector, &[]))?;
            written_job_reply(pool, job).await?
        }
        Route::Run(selector) => {
            let (id, project) = job_key(&db, scope, selector).await?;
            drop(db);
            run_job(family, selector, id, project).await?
        }
        Route::ListRuns(selector) => {
            let limit = limit(&query, 20, 100)?;
            let runs = match Uuid::parse_str(selector) {
                Ok(id) => match Jobs::by_id(&db, scope, id).await.map_err(domain)? {
                    Some(job) => {
                        Runs::list(&db, stored_id(&job.project_id)?, id, Some(limit), None)
                            .await
                            .map_err(domain)?
                            .items
                    }
                    None if matches!(
                        admission::of(parts),
                        Admission::Admitted(Caller::BrowserConfined(_))
                    ) =>
                    {
                        return Err(not_found("job", selector));
                    }
                    None => Vec::new(),
                },
                Err(_) => Vec::new(),
            };
            json!({"status": "success", "count": runs.len(), "runs": runs})
        }
        Route::GetRun(selector) => {
            let id = Uuid::parse_str(selector).map_err(|_| not_found("run", selector))?;
            let run = Runs::get_scoped(&db, scope, id)
                .await
                .map_err(domain)?
                .ok_or_else(|| not_found("run", selector))?;
            json!({"status": "success", "run": run})
        }
        Route::Output(selector) => {
            let id = Uuid::parse_str(selector).map_err(|_| not_found("run", selector))?;
            let run = Runs::get_scoped(&db, scope, id)
                .await
                .map_err(domain)?
                .ok_or_else(|| not_found("run", selector))?;
            let active = if matches!(run.status, RunStatus::Pending | RunStatus::Running) {
                lookup_job(&db, scope, &run.cron_job_id).await?.action_type == ActionType::Shell
            } else {
                false
            };
            return Ok(http_output::serve_unpublished(parts, active));
        }
    };
    Ok(json_response(Status::OK, payload))
}

async fn written_job_reply(pool: &Pool, job: CronJob) -> Reply {
    let db = pool
        .get()
        .await
        .map_err(|_| http::python::hub_unavailable())?;
    job_reply(&db, job).await
}

async fn job_key(db: &Client, scope: Option<Uuid>, selector: &str) -> Reply<(Uuid, Uuid)> {
    let job = lookup_job(db, scope, selector).await?;
    Ok((stored_id(&job.id)?, stored_id(&job.project_id)?))
}

fn stored_id(text: &str) -> Reply<Uuid> {
    Uuid::parse_str(text).map_err(|error| domain(DomainError::internal(error)))
}

fn legacy_bool_word(raw: &str) -> Option<bool> {
    match raw.to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" | "t" | "y" => Some(true),
        "0" | "false" | "off" | "no" | "f" | "n" => Some(false),
        _ => None,
    }
}

fn limit(query: &Query<'_>, default: u32, maximum: u32) -> Reply<u32> {
    let Some(raw) = query.get("limit") else {
        return Ok(default);
    };
    let loc = json!(["query", "limit"]);
    let value = raw.parse::<i64>().map_err(|_| {
        validation(
            "int_parsing",
            loc.clone(),
            "Input should be a valid integer, unable to parse string as an integer",
            json!(raw),
            None,
        )
    })?;
    if value < 1 {
        return Err(validation(
            "greater_than_equal",
            loc,
            "Input should be greater than or equal to 1",
            json!(raw),
            Some(json!({"ge": 1})),
        ));
    }
    if value > i64::from(maximum) {
        return Err(validation(
            "less_than_equal",
            loc,
            format!("Input should be less than or equal to {maximum}"),
            json!(raw),
            Some(json!({"le": maximum})),
        ));
    }
    Ok(value as u32)
}

fn validation(
    kind: &str,
    loc: Value,
    message: impl Into<String>,
    input: Value,
    ctx: Option<Value>,
) -> Rejection {
    let mut item = json!({"type": kind, "loc": loc, "msg": message.into(), "input": input});
    if let Some(ctx) = ctx {
        item["ctx"] = ctx;
    }
    (Status::UNPROCESSABLE_ENTITY, json!({"detail": [item]}))
}

fn coded(status: Status, code: &str, message: impl Into<String>) -> Rejection {
    (
        status,
        json!({"detail": {"code": code, "message": message.into()}}),
    )
}

fn not_found(kind: &str, id: &str) -> Rejection {
    detail(Status::NOT_FOUND, format!("Cron {kind} not found: {id}"))
}

fn detail(status: Status, message: impl Into<String>) -> Rejection {
    (status, json!({"detail": message.into()}))
}

fn domain(error: DomainError) -> Rejection {
    if crate::write::is_stale(&error) {
        scheduler_unavailable(&error)
    } else if error.class() == Class::Internal {
        detail(Status::INTERNAL_SERVER_ERROR, "Internal server error")
    } else {
        http::parts(&error)
    }
}

fn scheduler_unavailable(error: &DomainError) -> Rejection {
    coded(
        Status::SERVICE_UNAVAILABLE,
        crate::write::SCHEDULER_UNAVAILABLE,
        error.message(),
    )
}

pub(crate) fn json_response(status: Status, value: Value) -> Response<Body> {
    let mut response = Response::new(Body::from(value.to_string()));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}
