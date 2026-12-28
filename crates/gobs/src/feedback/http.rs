//! The feedback front-door family is dormant until explicitly selected.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, Response, StatusCode};
use chrono::{DateTime, SecondsFormat, Utc};
use gobby_core::admission::{self, Admission, BrowserScope, Caller, ObjectScope, Refusal};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::FamilyContext;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::{
    BoxFut, Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim, RouteFamily,
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    FeedbackConfig, FeedbackError, FeedbackFilter, FeedbackReadScope, FeedbackReviewService,
    Reviewer, ReviewerError, ReviewerResult,
};
use crate::admin::reply;

const ENTRIES: &str = "/api/feedback/entries";
const RUNS: &str = "/api/feedback/runs";
const STATUS: &str = "/api/feedback/status";
const REVIEW: &str = "/api/feedback/review";
const LATEST: &str = "/api/feedback/review/latest";
const NO_REVIEWER: &str = "feedback reviewer launch failed: configure session_feedback.review.agent with an enabled agent definition";
const BAD_PAGE: &str = "offset must be nonnegative and limit must be between 1 and 100";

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

const CLAIMS: &[RouteClaim] = &[
    claim(Method::POST, PathMatch::Exact(REVIEW)),
    claim(Method::GET, PathMatch::Exact(ENTRIES)),
    claim(Method::GET, PathMatch::Exact(RUNS)),
    claim(Method::GET, PathMatch::Exact(STATUS)),
    claim(Method::GET, PathMatch::Exact(LATEST)),
    claim(Method::GET, PathMatch::Template("/api/feedback/review/{}")),
    claim(
        Method::GET,
        PathMatch::Template("/api/feedback/review/{}/observations"),
    ),
    claim(
        Method::GET,
        PathMatch::Template("/api/feedback/review/{}/results"),
    ),
];

/// A trigger bound to live, admitted review execution. The daemon currently binds none.
pub trait ReviewTrigger: Send + Sync {
    fn run(&self, run: Uuid, dry_run: bool) -> BoxFut<'_, Result<Value, FeedbackError>>;
}

#[derive(Clone)]
pub struct FeedbackHttpReview(pub Arc<dyn ReviewTrigger>);

pub struct FeedbackFamily<S> {
    context: fn(&S) -> &FamilyContext,
}

impl<S> FeedbackFamily<S> {
    pub const fn new(context: fn(&S) -> &FamilyContext) -> Self {
        Self { context }
    }
}

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for FeedbackFamily<S> {
    fn name(&self) -> &'static str {
        "feedback"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/feedback"]
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Proxy
    }

    fn router(&self) -> Router<S> {
        Router::new()
    }

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        Some(&FeedbackBrowserScope)
    }

    fn route_claims(&self) -> &'static [RouteClaim] {
        CLAIMS
    }

    fn serve_claim<'a>(
        &'a self,
        state: &'a S,
        _peer: SocketAddr,
        request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        Box::pin(async move { Err(serve((self.context)(state), request).await) })
    }
}

struct FeedbackBrowserScope;

impl BrowserScope for FeedbackBrowserScope {
    fn object_scope(&self, method: &Method, path: &str) -> Option<ObjectScope> {
        if !CLAIMS
            .iter()
            .any(|claim| claim.matches(method, path, false))
        {
            return None;
        }
        Some(
            if *method != Method::GET || matches!(path, ENTRIES | LATEST) {
                ObjectScope::Refuse
            } else {
                ObjectScope::ProjectSelector
            },
        )
    }
}

type Answer = (StatusCode, Value);
type Params = BTreeMap<String, String>;

async fn serve(context: &FamilyContext, request: Request<Body>) -> Response<Body> {
    let (parts, body) = request.into_parts();
    let project = match admission::of(&parts) {
        Admission::Rejected(refusal) => return refusal.clone().into_response(),
        Admission::Unauthenticated => {
            return Refusal::new(StatusCode::UNAUTHORIZED, Some("missing_auth")).into_response();
        }
        Admission::Admitted(Caller::BrowserConfined(confinement)) => {
            let Ok(project) = confinement.project_id.parse() else {
                return forbidden().into_response();
            };
            Some(project)
        }
        Admission::Admitted(
            Caller::ApiKey { .. } | Caller::Browser { .. } | Caller::BreakGlass,
        ) => None,
        Admission::Admitted(_) => return forbidden().into_response(),
    };
    let path = parts.uri.path();
    if project.is_some() && (parts.method != Method::GET || matches!(path, ENTRIES | LATEST)) {
        return forbidden().into_response();
    }
    let Some(pool) = context.serve_pool() else {
        return reply(detail(
            StatusCode::SERVICE_UNAVAILABLE,
            "Feedback review is unavailable",
        ));
    };
    let service = FeedbackReviewService::new(pool.clone(), configuration(context));
    let result = if parts.method == Method::POST {
        post(context, &service, body).await
    } else {
        let params = form_urlencoded::parse(parts.uri.query().unwrap_or_default().as_bytes())
            .into_owned()
            .collect();
        read(&service, &pool, project, path, &params).await
    };
    reply(match result {
        Ok(body) => (StatusCode::OK, body),
        Err(answer) => answer,
    })
}

fn configuration(context: &FamilyContext) -> FeedbackConfig {
    let mut config = FeedbackConfig::default();
    let epoch = context.config_epoch();
    let values = &epoch.active_values;
    if let Some(name) = values
        .get("session_feedback.review.prompt_path")
        .and_then(Value::as_str)
    {
        config.prompt_name = name.into();
    }
    if let Some(limit) = values
        .get("session_feedback.review.max_rows_per_run")
        .and_then(Value::as_i64)
    {
        config.max_rows_per_run = limit;
    }
    if let Some(limit) = values
        .get("session_feedback.review.max_tasks_per_run")
        .and_then(Value::as_u64)
        .and_then(|limit| usize::try_from(limit).ok())
    {
        config.max_tasks_per_run = limit;
    }
    config
}

struct UnconfiguredReviewer;

impl Reviewer for UnconfiguredReviewer {
    async fn review(&self, _: &str, _: Uuid, _: Duration) -> Result<ReviewerResult, ReviewerError> {
        Err(ReviewerError::launch_failed(NO_REVIEWER, false))
    }
}

#[derive(Deserialize)]
struct ReviewRequest {
    #[serde(default)]
    dry_run: bool,
}

async fn post(
    context: &FamilyContext,
    service: &FeedbackReviewService,
    body: Body,
) -> Result<Value, Answer> {
    let body = to_bytes(body, 64 * 1024).await.map_err(|_| {
        detail(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Feedback review request is too large",
        )
    })?;
    let request: ReviewRequest = serde_json::from_slice(&body).map_err(|_| {
        detail(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid feedback review request",
        )
    })?;
    let id = Uuid::new_v4();
    let result = if let Some(trigger) = context.extension::<FeedbackHttpReview>() {
        trigger.0.run(id, request.dry_run).await
    } else {
        service
            .run_review(&UnconfiguredReviewer, id, request.dry_run, Utc::now())
            .await
    };
    let mut result = result.map_err(|error| {
        let message = match error {
            FeedbackError::Reviewer(error) if error.to_string() == NO_REVIEWER => {
                NO_REVIEWER.to_owned()
            }
            FeedbackError::Invalid(message)
                if message
                    == format!(
                        "Prompt template not found: {}",
                        configuration(context).prompt_name
                    ) =>
            {
                message
            }
            _ => "Feedback review is unavailable".into(),
        };
        detail(StatusCode::INTERNAL_SERVER_ERROR, &message)
    })?;
    result["success"] = json!(true);
    Ok(result)
}

async fn read(
    service: &FeedbackReviewService,
    pool: &Pool,
    project: Option<Uuid>,
    path: &str,
    params: &Params,
) -> Result<Value, Answer> {
    let scope = project.map_or(FeedbackReadScope::Operator, FeedbackReadScope::Project);
    let result = match path {
        ENTRIES => entries(service, params).await?,
        RUNS => {
            let (_, limit) = pagination(params, 20)?;
            json!({"success":true, "runs": runs(service, project, limit).await?})
        }
        STATUS => {
            let latest = runs(service, project, 1).await?.into_iter().next();
            let (backlog, schedule) = if let Some(project) = project {
                (
                    service.project_backlog(project).await.map_err(read_error)?,
                    None,
                )
            } else {
                (
                    service.backlog_count().await.map_err(read_error)?,
                    schedule(pool).await.map_err(read_error)?,
                )
            };
            json!({"success":true,"backlog":backlog,"latest_run":latest,"schedule":schedule})
        }
        LATEST => {
            let mut run = service
                .latest_run()
                .await
                .map_err(read_error)?
                .ok_or_else(|| detail(StatusCode::NOT_FOUND, "no feedback review runs recorded"))?;
            run_dates(&mut run);
            json!({"success":true,"run":run})
        }
        _ => run_response(service, scope, path, params).await?,
    };
    Ok(result)
}

async fn entries(service: &FeedbackReviewService, params: &Params) -> Result<Value, Answer> {
    let kind = filter(
        params,
        "kind",
        &[
            "friction",
            "bug",
            "noise",
            "surprise",
            "missing-affordance",
            "useful",
            "other",
        ],
    )?;
    let frequency = filter(params, "frequency", &["once", "repeated", "always"])?;
    let disposition = filter(
        params,
        "disposition",
        &["worked-around", "filed-task", "fixed", "escalated", "noted"],
    )?;
    let unreviewed = match params
        .get("unreviewed")
        .map(|value| value.to_ascii_lowercase())
        .as_deref()
    {
        Some("true" | "1" | "t" | "yes" | "on" | "y") => true,
        None | Some("false" | "0" | "f" | "no" | "off" | "n") => false,
        Some(_) => {
            return Err(detail(
                StatusCode::UNPROCESSABLE_ENTITY,
                "unreviewed must be a boolean",
            ));
        }
    };
    let (_, limit) = pagination(params, 50)?;
    let mut entries = service
        .list_feedback(
            limit,
            FeedbackFilter {
                unreviewed,
                kind,
                frequency,
                disposition,
            },
        )
        .await
        .map_err(read_error)?;
    for entry in &mut entries {
        normalize_date(entry, "created_at");
    }
    Ok(json!({"success":true,"entries":entries}))
}

fn filter<'a>(params: &'a Params, key: &str, allowed: &[&str]) -> Result<Option<&'a str>, Answer> {
    let value = params.get(key).map(String::as_str);
    if value.is_some_and(|value| !allowed.contains(&value)) {
        return Err(detail(
            StatusCode::UNPROCESSABLE_ENTITY,
            &format!("{key} must be one of {}", allowed.join(", ")),
        ));
    }
    Ok(value)
}

fn pagination(params: &Params, default: i64) -> Result<(usize, i64), Answer> {
    let number = |key: &str, default| {
        params
            .get(key)
            .map_or(Ok(default), |value| value.parse())
            .map_err(|_| {
                detail(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    &format!("{key} must be an integer"),
                )
            })
    };
    let offset = usize::try_from(number("offset", 0)?)
        .map_err(|_| detail(StatusCode::BAD_REQUEST, BAD_PAGE))?;
    let limit = number("limit", default)?;
    if !(1..=100).contains(&limit) {
        return Err(detail(StatusCode::BAD_REQUEST, BAD_PAGE));
    }
    Ok((offset, limit))
}

async fn runs(
    service: &FeedbackReviewService,
    project: Option<Uuid>,
    limit: i64,
) -> Result<Vec<Value>, Answer> {
    let mut rows = if let Some(project) = project {
        service.project_runs(project, limit).await
    } else {
        service.list_runs(limit).await
    }
    .map_err(read_error)?;
    for row in &mut rows {
        if let Some(row) = row.as_object_mut() {
            row.remove("observations");
        }
        run_dates(row);
    }
    Ok(rows)
}

async fn schedule(pool: &Pool) -> Result<Option<Value>, FeedbackError> {
    let client = pool.get().await?;
    let row = client
        .query_opt(
            "SELECT jsonb_build_object('enabled', enabled, 'cron_expr', cron_expr,
                                   'timezone', timezone, 'next_run_at', next_run_at,
                                   'last_status', last_status)
         FROM cron_jobs WHERE is_system AND action_type = 'handler'
            AND action_config->>'handler' = 'feedback.review' ORDER BY id LIMIT 1",
            &[],
        )
        .await?;
    Ok(row.map(|row| {
        let mut schedule = row.get(0);
        normalize_date(&mut schedule, "next_run_at");
        schedule
    }))
}

async fn run_response(
    service: &FeedbackReviewService,
    scope: FeedbackReadScope,
    path: &str,
    params: &Params,
) -> Result<Value, Answer> {
    let run = path
        .strip_prefix("/api/feedback/review/")
        .ok_or_else(|| detail(StatusCode::NOT_FOUND, "Feedback review route not found"))?;
    let (id, suffix) = run.split_once('/').unwrap_or((run, ""));
    let id: Uuid = id
        .parse()
        .map_err(|_| detail(StatusCode::NOT_FOUND, "Feedback review run not found"))?;
    if suffix.is_empty() {
        let mut run = service
            .visible_run(scope, id)
            .await
            .map_err(read_error)?
            .ok_or_else(|| {
                let message = match scope {
                    FeedbackReadScope::Operator => format!("feedback review run not found: {id}"),
                    _ => "Feedback review run not found".into(),
                };
                detail(StatusCode::NOT_FOUND, &message)
            })?;
        run_dates(&mut run);
        return Ok(json!({"success":true,"run":run}));
    }
    let (offset, limit) = pagination(params, 50)?;
    match suffix {
        "observations" => service
            .visible_observations_page(scope, id, offset, limit)
            .await
            .map_err(read_error),
        "results" => service
            .visible_results_page(scope, id, offset, limit)
            .await
            .map_err(read_error),
        _ => Err(detail(
            StatusCode::NOT_FOUND,
            "Feedback review route not found",
        )),
    }
}

fn run_dates(run: &mut Value) {
    for key in ["window_start", "window_end", "created_at", "completed_at"] {
        normalize_date(run, key);
    }
}

fn normalize_date(object: &mut Value, key: &str) {
    if let Some(date) = object[key]
        .as_str()
        .and_then(|date| DateTime::parse_from_rfc3339(date).ok())
    {
        object[key] = json!(date.to_utc().to_rfc3339_opts(SecondsFormat::AutoSi, true));
    }
}

fn read_error(error: FeedbackError) -> Answer {
    match error {
        FeedbackError::Invalid(message) => detail(StatusCode::BAD_REQUEST, &message),
        _ => detail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Feedback review is unavailable",
        ),
    }
}

fn detail(status: StatusCode, message: &str) -> Answer {
    (status, json!({"detail":message}))
}

fn forbidden() -> Refusal {
    Refusal::new(StatusCode::FORBIDDEN, Some("browser_route_forbidden"))
}
