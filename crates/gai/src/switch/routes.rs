//! HTTP boundary for the embedding switch coordinator.

use std::{net::SocketAddr, sync::Arc};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{FromRef, Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header::CONTENT_TYPE, request::Parts};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use gobby_core::admission::{self, Admission, CallerClass, Refusal};
use gobby_core::config::QdrantConfig;
use gobby_core::embedding_generation::{CollectionRebuildSeam, SwitchPhase};
use gobby_core::family::FamilyContext;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::{
    BoxFut, Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim, RouteFamily,
};
use gobby_runtime::secrets::SecretStore;
use serde_json::{Value, json};
use tower_service::Service as _;

use super::coordinator::{
    CoordinatorError, EmbeddingSwitchCoordinator, SwitchOperationStatus, phase_name,
};
use super::{NativeSwitchRunner, StageError, StageRequest};
use crate::config::{AiConfigSnapshot, EmbeddingBinding};
use crate::host::AiHost;

const STATUS: &str = "/api/embeddings/switch/status";
const START: &str = "/api/embeddings/switch/start";
const RESUME: &str = "/api/embeddings/switch/resume";
const ABORT: &str = "/api/embeddings/switch/abort";
const BODY_LIMIT: usize = 64 * 1024;

const fn claim(method: Method, path: &'static str) -> RouteClaim {
    RouteClaim {
        method: Some(method),
        path: PathMatch::Exact(path),
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    }
}

static CLAIMS: [RouteClaim; 4] = [
    claim(Method::GET, STATUS),
    claim(Method::POST, START),
    claim(Method::POST, RESUME),
    claim(Method::POST, ABORT),
];

/// Supplied by the host when both collection owners can perform rebuilds.
pub struct SwitchRouteInputs {
    pub memory: Arc<dyn CollectionRebuildSeam>,
    pub tools: Arc<dyn CollectionRebuildSeam>,
    pub host: Arc<dyn AiHost>,
    pub secrets: Arc<SecretStore>,
    pub qdrant: QdrantConfig,
    pub deployment_token: String,
}

impl SwitchRouteInputs {
    pub fn coordinator(&self, pool: Arc<Pool>) -> EmbeddingSwitchCoordinator {
        let runner = NativeSwitchRunner::new(
            Arc::clone(&pool),
            Arc::clone(&self.secrets),
            Arc::clone(&self.host),
            self.qdrant.clone(),
            Arc::clone(&self.memory),
            Arc::clone(&self.tools),
        );
        EmbeddingSwitchCoordinator::new(pool, Arc::clone(&self.secrets), Arc::new(runner))
    }

    async fn binding(
        &self,
        context: &FamilyContext,
        revision: i64,
    ) -> Result<Option<EmbeddingBinding>, CoordinatorError> {
        let pool = context.serve_pool().ok_or(CoordinatorError::Unavailable)?;
        let snapshot = AiConfigSnapshot::capture(&pool, &self.deployment_token)
            .await
            .map_err(|_| CoordinatorError::Unavailable)?;
        match snapshot {
            Some(snapshot) if snapshot.revision() == revision => snapshot
                .embedding_binding(self.secrets.as_ref())
                .await
                .map(Some)
                .map_err(|_| CoordinatorError::Unavailable),
            None => Ok(None),
            Some(_) => Err(CoordinatorError::Unavailable),
        }
    }
}

/// The switch family stays on the default proxy backend until activation.
pub struct EmbeddingSwitchFamily;

pub static AI_EMBEDDING_SWITCH: EmbeddingSwitchFamily = EmbeddingSwitchFamily;

impl<S> RouteFamily<S> for EmbeddingSwitchFamily
where
    S: Clone + Send + Sync + 'static,
    Arc<FamilyContext>: FromRef<S>,
{
    fn name(&self) -> &'static str {
        "ai-embedding-switch"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/embeddings/switch"]
    }

    fn router(&self) -> Router<S> {
        Router::new()
            .route(STATUS, get(status))
            .route(START, post(mutate))
            .route(RESUME, post(mutate))
            .route(ABORT, post(mutate))
    }

    fn claims(&self, _parts: &Parts) -> bool {
        false
    }

    fn route_claims(&self) -> &'static [RouteClaim] {
        &CLAIMS
    }

    fn claim_enabled(&self, state: &S) -> bool {
        Arc::<FamilyContext>::from_ref(state)
            .extension::<EmbeddingSwitchCoordinator>()
            .is_some()
    }

    fn serve_claim<'a>(
        &'a self,
        state: &'a S,
        _peer: SocketAddr,
        request: Request,
    ) -> BoxFut<'a, Result<Request, Response>> {
        Box::pin(async move {
            let mut router: Router =
                <Self as RouteFamily<S>>::router(self).with_state(state.clone());
            match router.call(request).await {
                Ok(response) => Err(response),
                Err(never) => match never {},
            }
        })
    }
}

async fn status(State(context): State<Arc<FamilyContext>>) -> Response {
    let Some(coordinator) = context.extension::<EmbeddingSwitchCoordinator>() else {
        return unavailable();
    };
    reply(coordinator.status().await)
}

async fn mutate(State(context): State<Arc<FamilyContext>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let admitted = admission::of(&parts);
    if let Admission::Rejected(refusal) = admitted {
        return refusal.clone().into_response();
    }
    if !matches!(
        admitted.class(),
        Some(CallerClass::ApiKey | CallerClass::BreakGlass | CallerClass::Browser)
    ) {
        return Refusal::new(StatusCode::FORBIDDEN, Some("route_not_permitted")).into_response();
    }
    let Some(coordinator) = context.extension::<EmbeddingSwitchCoordinator>() else {
        return unavailable();
    };
    match parts.uri.path() {
        ABORT => reply(coordinator.abort(None).await),
        RESUME => {
            let Some(inputs) = context.extension::<SwitchRouteInputs>() else {
                return unavailable();
            };
            reply(
                coordinator
                    .resume_with(|phase, revision| async move {
                        match phase {
                            SwitchPhase::Staging
                            | SwitchPhase::Building
                            | SwitchPhase::Flipping => inputs.binding(&context, revision).await,
                            SwitchPhase::Active | SwitchPhase::Gc | SwitchPhase::Aborted => {
                                Ok(None)
                            }
                        }
                    })
                    .await,
            )
        }
        START => start(&context, &coordinator, &parts.headers, body).await,
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn start(
    context: &FamilyContext,
    coordinator: &EmbeddingSwitchCoordinator,
    headers: &HeaderMap,
    body: Body,
) -> Response {
    let payload = match start_payload(headers, body).await {
        Ok(payload) => payload,
        Err(error) => return detail(error.status, error.detail),
    };
    let Some(inputs) = context.extension::<SwitchRouteInputs>() else {
        return unavailable();
    };
    let request = StageRequest {
        catalog_key: &payload.catalog_key,
        provider: payload.provider.as_deref(),
        api_base: payload.api_base.as_deref(),
        model: payload.model.as_deref(),
    };
    reply(
        coordinator
            .start_request_captured(request, inputs.host.as_ref(), |revision| {
                inputs.binding(context, revision)
            })
            .await,
    )
}

#[derive(serde::Deserialize)]
struct StartPayload {
    catalog_key: String,
    provider: Option<String>,
    api_base: Option<String>,
    model: Option<String>,
}

#[derive(Debug)]
struct StartPayloadError {
    status: StatusCode,
    detail: Value,
}

async fn start_payload(headers: &HeaderMap, body: Body) -> Result<StartPayload, StartPayloadError> {
    // FastAPI attempts JSON decoding without a content type. With a non-JSON
    // content type the body is invalid for this object-valued request.
    if let Some(content_type) = headers.get(CONTENT_TYPE) {
        let value = content_type.to_str().unwrap_or_default();
        let media_type = value
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let json_type = media_type == "application/json"
            || media_type
                .strip_prefix("application/")
                .is_some_and(|subtype| subtype.ends_with("+json"));
        if !json_type {
            return Err(invalid_body_type());
        }
    }
    let bytes = to_bytes(body, BODY_LIMIT)
        .await
        .map_err(|_| StartPayloadError {
            status: StatusCode::PAYLOAD_TOO_LARGE,
            detail: json!("Request body is too large"),
        })?;
    let payload: Value = serde_json::from_slice(&bytes).map_err(|_| StartPayloadError {
        status: StatusCode::UNPROCESSABLE_ENTITY,
        detail: json!([
            {"type": "json_invalid", "loc": ["body"], "msg": "Invalid JSON"}
        ]),
    })?;
    if !payload.is_object() {
        return Err(invalid_body_type());
    }
    let mut errors = Vec::new();
    for field in ["catalog_key", "provider", "api_base", "model"] {
        match payload.get(field) {
            None if field == "catalog_key" => errors.push(json!({
                "type": "missing", "loc": ["body", field], "msg": "Field required",
            })),
            Some(value) if !(value.is_string() || field != "catalog_key" && value.is_null()) => {
                errors.push(json!({"type": "string_type", "loc": ["body", field],
                    "msg": "Input should be a valid string"}));
            }
            _ => {}
        }
    }
    if errors.is_empty() {
        serde_json::from_value(payload).map_err(|_| StartPayloadError {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            detail: json!("Invalid switch request"),
        })
    } else {
        Err(StartPayloadError {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            detail: json!(errors),
        })
    }
}

fn invalid_body_type() -> StartPayloadError {
    StartPayloadError {
        status: StatusCode::UNPROCESSABLE_ENTITY,
        detail: json!([
            {"type": "model_attributes_type", "loc": ["body"], "msg": "Input should be a valid dictionary or object to extract fields from"}
        ]),
    }
}

fn reply(result: Result<SwitchOperationStatus, CoordinatorError>) -> Response {
    match result {
        Ok(value) if value.status == "too_late" => detail(StatusCode::CONFLICT, json!(value)),
        Ok(value) => json_response(StatusCode::OK, json!(value)),
        Err(CoordinatorError::Unavailable) => unavailable(),
        Err(CoordinatorError::Active(run_id)) => detail(
            StatusCode::CONFLICT,
            json!(format!("Embedding switch {run_id} is already active")),
        ),
        Err(CoordinatorError::PersistedConflict { run_id, phase }) => detail(
            StatusCode::CONFLICT,
            json!(format!(
                "Embedding switch already active (run_id={run_id}, phase={}). Use --status, --resume, or --abort.",
                phase_name(phase)
            )),
        ),
        Err(CoordinatorError::Stage(error)) => {
            let message = match error {
                StageError::CredentialOriginMismatch => {
                    "Embedding credential is bound to the configured provider origin".to_owned()
                }
                StageError::LmStudioLoadedModelCount(count) => {
                    let found = if count == 0 {
                        "0: none".to_owned()
                    } else {
                        count.to_string()
                    };
                    format!(
                        "lmstudio embedding switch needs exactly one loaded embedding model (found {found}); load one in LM Studio or pass --model"
                    )
                }
                _ => error.to_string(),
            };
            detail(StatusCode::BAD_REQUEST, json!(message))
        }
    }
}

fn unavailable() -> Response {
    detail(
        StatusCode::SERVICE_UNAVAILABLE,
        json!("Embedding switch service is unavailable"),
    )
}

fn detail(status: StatusCode, detail: Value) -> Response {
    json_response(status, json!({"detail": detail}))
}

fn json_response(status: StatusCode, body: Value) -> Response {
    (
        status,
        [(CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[tokio::test]
    async fn provider_detection_failure_returns_bad_request_with_guidance() {
        let response = reply(Err(CoordinatorError::Stage(
            StageError::ProviderDetectionFailed("(unset api_base)".into()),
        )));
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(response.into_body(), BODY_LIMIT)
            .await
            .expect("read provider detection failure");
        assert_eq!(
            serde_json::from_slice::<Value>(&body).expect("decode provider detection failure"),
            json!({
                "detail": "Cannot identify the embedding server at (unset api_base); pass --provider explicitly."
            })
        );
    }

    #[tokio::test]
    async fn start_accepts_json_with_or_without_a_json_content_type() {
        for content_type in [
            None,
            Some("application/json"),
            Some("application/example+json; charset=utf-8"),
        ] {
            let mut headers = HeaderMap::new();
            if let Some(content_type) = content_type {
                headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
            }
            let payload = start_payload(&headers, Body::from(r#"{"catalog_key":"fixture"}"#))
                .await
                .expect("JSON object is accepted");
            assert_eq!(payload.catalog_key, "fixture");
        }
    }

    #[tokio::test]
    async fn start_refuses_wrong_media_type_and_malformed_json_with_422() {
        for (content_type, body) in [
            ("text/plain", r#"{"catalog_key":"fixture"}"#),
            ("application/json", "{"),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
            let error = start_payload(&headers, Body::from(body))
                .await
                .err()
                .expect("invalid switch request is refused");
            assert_eq!(error.status, StatusCode::UNPROCESSABLE_ENTITY);
        }
    }
}
