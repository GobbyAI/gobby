//! HTTP projections of agent spawn and its read-only prompt preview.

mod input;
mod managed;
mod store;

use axum::{
    Json,
    body::Body,
    http::{Request, Response, StatusCode},
    response::IntoResponse,
};
use futures_util::future::join_all;
use gobby_agents::admission::agent_http_admission_class;
use gobby_agents::family::{SpawnHttpHandler, SpawnRoute};
use gobby_core::admission::{Caller, Refusal};
use gobby_core::family::{Extensions, FamilyContext, LeaseState};
use gobby_core::postgres_pool::{FenceCapture, Pool, RowError, TransactionError};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use uuid::Uuid;

use self::input::Input;

static BATCH_PERMITS: Semaphore = Semaphore::const_new(5);

/// Bind the HTTP handler without registering or selecting the agents route family.
pub fn install(extensions: &mut Extensions) {
    extensions.insert(SpawnHttpHandler(|ctx, route, request| -> BoxFut<'_, _> {
        Box::pin(serve(ctx, route, request))
    }));
}

struct Failure {
    status: StatusCode,
    body: Value,
}

impl Failure {
    fn detail(status: StatusCode, detail: impl Into<Value>) -> Self {
        Self {
            status,
            body: json!({"detail": detail.into()}),
        }
    }

    fn bad(detail: impl Into<Value>) -> Self {
        Self::detail(StatusCode::BAD_REQUEST, detail)
    }

    fn validation(errors: Vec<Value>) -> Self {
        Self::detail(StatusCode::UNPROCESSABLE_ENTITY, json!(errors))
    }

    fn internal() -> Self {
        Self::detail(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error")
    }

    fn lease() -> Self {
        Self::detail(
            StatusCode::SERVICE_UNAVAILABLE,
            "Active daemon lease required",
        )
    }

    fn routed(error: &str, code: &str) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            body: json!({"success": false, "error": error, "error_code": code}),
        }
    }

    fn response(self) -> Response<Body> {
        (self.status, Json(self.body)).into_response()
    }

    fn batch_item(mut self) -> Value {
        if self.body.get("error_code").is_some() {
            self.body
        } else {
            let body = self
                .body
                .as_object_mut()
                .expect("failure body is an object");
            if let Some(detail) = body.remove("detail") {
                body.insert("error".into(), detail);
            }
            body.insert("success".into(), json!(false));
            self.body
        }
    }
}

impl From<TransactionError> for Failure {
    fn from(error: TransactionError) -> Self {
        match error {
            TransactionError::Stale(_) | TransactionError::Unfenced => Self::lease(),
            _ => Self::internal(),
        }
    }
}

impl From<tokio_postgres::Error> for Failure {
    fn from(_: tokio_postgres::Error) -> Self {
        Self::internal()
    }
}

impl From<RowError> for Failure {
    fn from(_: RowError) -> Self {
        Self::internal()
    }
}

struct RouteContext<'a> {
    family: &'a FamilyContext,
    pool: &'a Pool,
    caller: &'a Caller,
    origin: Option<Uuid>,
}

impl RouteContext<'_> {
    fn owns_machine(&self, owner: Uuid) -> bool {
        match self.caller {
            Caller::ApiKey { user_id, .. } | Caller::Browser { user_id } => {
                user_id.parse::<Uuid>().ok() == Some(owner)
            }
            Caller::BreakGlass => true,
            _ => false,
        }
    }

    fn lease(&self) -> Result<(), Failure> {
        if self.family.lease_state() != Some(LeaseState::Active) {
            return Err(Failure::lease());
        }
        let capture = FenceCapture::current_for(self.pool).ok_or_else(Failure::lease)?;
        capture.with_current_binding(self.pool, || ())?;
        Ok(())
    }

    async fn verify_write(&self) -> Result<(), Failure> {
        self.lease()?;
        self.pool
            .fenced_transaction(None, async |_| self.lease())
            .await
    }

    async fn task_updated(&self, task_ref: &str) {
        let Some(capture) = FenceCapture::current_for(self.pool) else {
            return;
        };
        let frame = json!({"type": "task_updated", "task_id": task_ref});
        let _ = self
            .pool
            .fenced_transaction(None, async |_| {
                capture.with_current_binding(self.pool, || {
                    if self.family.lease_state() != Some(LeaseState::Active) {
                        return Err(Failure::lease());
                    }
                    let _ = self
                        .family
                        .publisher()
                        .publish_frames(&frame, vec![frame.to_string()]);
                    Ok(())
                })?
            })
            .await;
    }
}

async fn serve(
    family: &FamilyContext,
    route: SpawnRoute,
    request: Request<Body>,
) -> Response<Body> {
    let (parts, body) = request.into_parts();
    let caller = match agent_http_admission_class(&parts) {
        Ok(Caller::BrowserConfined(_)) => {
            return Refusal::new(StatusCode::FORBIDDEN, Some("browser_authority_refused"))
                .into_response();
        }
        Ok(caller) => caller,
        Err(refusal) => return refusal.into_response(),
    };
    let Some(pool) = family.serve_pool() else {
        return Failure::detail(StatusCode::SERVICE_UNAVAILABLE, "hub unavailable").response();
    };
    let origin = match (route, caller) {
        (SpawnRoute::Single, Caller::ApiKey { machine_id, .. }) => machine_id.parse().ok(),
        _ => None,
    };
    let ctx = RouteContext {
        family,
        pool: &pool,
        caller,
        origin,
    };
    let result = match route {
        SpawnRoute::Single => single(&ctx, body).await,
        SpawnRoute::Batch => batch(&ctx, body).await,
        SpawnRoute::Preview => preview(&ctx, parts.uri.query()).await,
    };
    match result {
        Ok(body) => Json(body).into_response(),
        Err(failure) => failure.response(),
    }
}

async fn single(ctx: &RouteContext<'_>, body: Body) -> Result<Value, Failure> {
    spawn(ctx, input::single(&input::read(body).await?)?).await
}

async fn batch(ctx: &RouteContext<'_>, body: Body) -> Result<Value, Failure> {
    let items = input::batch(&input::read(body).await?)?;
    let capture = FenceCapture::current_for(ctx.pool).ok_or_else(Failure::lease)?;
    // Poll item futures in the request, so dropping it drops every pending item and permit.
    let results = join_all(items.into_iter().map(|input| {
        capture.with_own_flag().scope(async move {
            let Ok(_permit) = BATCH_PERMITS.acquire().await else {
                return Failure::lease().batch_item();
            };
            match spawn(ctx, input).await {
                Ok(result) => result,
                Err(error) => error.batch_item(),
            }
        })
    }))
    .await;
    let succeeded = results
        .iter()
        .filter(|item| item["success"] == true)
        .count();
    Ok(json!({"succeeded": succeeded, "failed": results.len() - succeeded, "results": results}))
}

async fn preview(ctx: &RouteContext<'_>, query: Option<&str>) -> Result<Value, Failure> {
    let mut task_ref = None;
    let mut agent = "default".into();
    for (key, value) in form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
        match key.as_ref() {
            "task_id" => task_ref = Some(value),
            "agent_name" => agent = value,
            _ => {}
        }
    }
    let task_ref = task_ref.ok_or_else(|| {
        Failure::validation(vec![json!({
            "type": "missing", "loc": ["query", "task_id"], "msg": "Field required", "input": null,
        })])
    })?;
    let task = store::task(ctx.pool, &task_ref).await?.ok_or_else(|| {
        Failure::detail(
            StatusCode::NOT_FOUND,
            format!("Task '{task_ref}' not found"),
        )
    })?;
    let prompt = store::prompt(ctx.pool, &task).await;
    let preamble = store::preamble(ctx.pool, &agent, None).await?;
    Ok(json!({"status": "success", "prompt": prompt, "preamble": preamble}))
}

async fn spawn(ctx: &RouteContext<'_>, mut input: Input) -> Result<Value, Failure> {
    if input.web_chat {
        if input.args.network.is_some() {
            return Err(Failure::bad(
                "network requires a managed agent spawn; web_chat is unsupported",
            ));
        }
        if input
            .args
            .extra_write_paths
            .as_ref()
            .is_some_and(|paths| !paths.is_empty())
        {
            return Err(Failure::bad(
                "External write grants require a managed agent spawn",
            ));
        }
        if input.args.machine.is_some() {
            return Err(Failure::bad(
                "machine requires a managed agent spawn; web_chat is unsupported",
            ));
        }
    }
    ctx.lease()?;
    let task = store::task(ctx.pool, &input.task_ref)
        .await?
        .ok_or_else(|| Failure::bad(format!("Task '{}' not found", input.task_ref)))?;
    ctx.verify_write().await?;
    if input.args.prompt.is_empty() {
        input.args.prompt = store::prompt(ctx.pool, &task).await;
    }
    if input.web_chat {
        store::web_chat(ctx, &task, input).await
    } else {
        managed::spawn(ctx, &task, input).await
    }
}
