//! Dormant HTTP entry point for creating a durable web-chat session.

use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, HeaderValue, Request, Response, StatusCode, header::CONTENT_TYPE};
use gobby_core::admission::{self, Admission, Caller, Refusal};
use gobby_core::route_family::BoxFut;
use gobby_sessions::model::{McpSession, SessionRow, TaskRefs};
use serde_json::{Map, Value, json};
use uuid::Uuid;

pub const PATH: &str = "/api/sessions/web-chat";

const STRING_FIELDS: [&str; 6] = [
    "provider",
    "project_id",
    "cwd",
    "model",
    "reasoning_effort",
    "chat_mode",
];

/// The canonical inputs to the durable registration operation.
#[derive(Debug, PartialEq, Eq)]
pub struct Registration {
    pub project_id: String,
    pub machine_id: Uuid,
    pub source: &'static str,
    pub model: Option<String>,
    pub is_local: bool,
    pub chat_mode: Option<String>,
    pub sandbox_enabled: bool,
    pub sandbox_policy_hash: String,
}

/// Registration values derived from the local daemon and its active policy.
pub struct RegistrationContext {
    pub machine_id: Uuid,
    pub is_local: bool,
    pub sandbox_policy_hash: String,
}

#[derive(Debug, Clone)]
pub enum CreateError {
    InvalidValue(String),
    MachineNotRegistered(String),
    Internal,
}

/// Resolves project and local daemon context and stores the resulting session.
pub trait SessionCreateHost: Send + Sync {
    fn resolve_project<'a>(
        &'a self,
        cwd: Option<&'a str>,
    ) -> BoxFut<'a, Result<String, CreateError>>;
    fn registration_context(
        &self,
        source: &str,
        model: Option<&str>,
    ) -> Result<RegistrationContext, CreateError>;
    fn register(&self, input: Registration) -> BoxFut<'_, Result<SessionRow, CreateError>>;
}

/// Request handler to be mounted with the durable session owner at activation.
pub struct SessionCreateRoute<H> {
    host: Option<H>,
}

impl<H: SessionCreateHost> SessionCreateRoute<H> {
    pub fn new(host: Option<H>) -> Self {
        Self { host }
    }

    /// Serve an admitted or rejected POST matched by the front door at [`PATH`].
    pub async fn serve(&self, request: Request<Body>) -> Response<Body> {
        let (parts, body) = request.into_parts();
        if let Err(refusal) = admit(admission::of(&parts)) {
            return refusal.into_response();
        }
        let fields = match read_fields(&parts.headers, body).await {
            Ok(fields) => fields,
            Err(response) => return *response,
        };
        let Some(host) = &self.host else {
            return detail(
                StatusCode::SERVICE_UNAVAILABLE,
                json!("Session manager not available"),
            );
        };

        match create(host, &fields).await {
            Ok(row) => {
                let refs = TaskRefs {
                    claimed_task_refs: Some(None),
                    created_task_refs: Some(None),
                    closed_task_refs: Some(None),
                };
                json_response(
                    StatusCode::OK,
                    json!({"status": "created", "session": McpSession::from_row(&row, refs)}),
                )
            }
            Err(CreateError::InvalidValue(value)) => detail(StatusCode::BAD_REQUEST, json!(value)),
            Err(CreateError::MachineNotRegistered(value)) => {
                detail(StatusCode::CONFLICT, json!(value))
            }
            Err(CreateError::Internal) => detail(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!("Internal server error"),
            ),
        }
    }
}

pub(crate) fn admit(admission: &Admission) -> Result<(), Refusal> {
    let refused = |status, code| Err(Refusal::new(status, Some(code)));
    match admission {
        Admission::Rejected(refusal) => Err(refusal.clone()),
        Admission::Unauthenticated => refused(StatusCode::UNAUTHORIZED, "missing_auth"),
        Admission::Admitted(caller) => match caller {
            Caller::ApiKey { .. } | Caller::BreakGlass | Caller::Browser { .. } => Ok(()),
            Caller::BrowserConfined(_) => {
                refused(StatusCode::FORBIDDEN, "browser_authority_refused")
            }
            Caller::Agent(_)
            | Caller::AgentRenewal(_)
            | Caller::RuntimeGrant(_)
            | Caller::Internal { .. }
            | Caller::DaemonOwned { .. } => {
                refused(StatusCode::UNAUTHORIZED, "route_not_permitted")
            }
        },
    }
}

async fn read_fields(
    headers: &HeaderMap,
    body: Body,
) -> Result<Map<String, Value>, Box<Response<Body>>> {
    let bytes = to_bytes(body, usize::MAX).await.map_err(|_| {
        Box::new(detail(
            StatusCode::BAD_REQUEST,
            json!("There was an error parsing the body"),
        ))
    })?;
    let value = if bytes.is_empty() {
        Value::Null
    } else if is_json(headers) {
        let text = admission::json_text(&bytes).ok_or_else(|| {
            Box::new(detail(
                StatusCode::BAD_REQUEST,
                json!("There was an error parsing the body"),
            ))
        })?;
        serde_json::from_str(&text).map_err(|error| {
            validation(vec![json!({"type": "json_invalid", "loc": ["body"],
                "msg": "JSON decode error", "input": {}, "ctx": {"error": error.to_string()}})])
        })?
    } else {
        Value::String(String::from_utf8_lossy(&bytes).into_owned())
    };
    let fields = match value {
        Value::Object(fields) => fields,
        Value::Null => {
            return Err(validation(vec![
                json!({"type": "missing", "loc": ["body"], "msg": "Field required", "input": null}),
            ]));
        }
        input => {
            return Err(validation(vec![
                json!({"type": "model_attributes_type", "loc": ["body"],
            "msg": "Input should be a valid dictionary or object to extract fields from", "input": input}),
            ]));
        }
    };
    let errors: Vec<_> = STRING_FIELDS.iter().filter_map(|field| {
        let input = fields.get(*field)?;
        if input.is_string() || input.is_null() {
            return None;
        }
        Some(json!({"type": "string_type", "loc": ["body", field], "msg": "Input should be a valid string", "input": input}))
    }).collect();
    if errors.is_empty() {
        Ok(fields)
    } else {
        Err(validation(errors))
    }
}

fn is_json(headers: &HeaderMap) -> bool {
    headers.get(CONTENT_TYPE).is_none_or(|header| {
        let media_type = header
            .to_str()
            .unwrap_or_default()
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        media_type
            .strip_prefix("application/")
            .is_some_and(|subtype| subtype == "json" || subtype.ends_with("+json"))
    })
}

async fn create(
    host: &impl SessionCreateHost,
    fields: &Map<String, Value>,
) -> Result<SessionRow, CreateError> {
    let get = |name| fields.get(name).and_then(Value::as_str);
    let source = match get("provider") {
        None | Some("" | "claude") => "claude",
        Some("grok") => "grok",
        Some("codex") => "codex",
        Some("droid") => "droid",
        Some("agy") => "agy",
        Some(_) => {
            return Err(CreateError::InvalidValue(
                "Invalid provider. Must be one of: claude, grok, codex, droid, agy".into(),
            ));
        }
    };
    let project_id = match get("project_id") {
        None | Some("") => host.resolve_project(get("cwd")).await?,
        Some(explicit) => explicit.to_owned(),
    };
    let model = get("model").filter(|value| !value.is_empty());
    let chat_mode = get("chat_mode").filter(|value| !value.is_empty());
    let RegistrationContext {
        machine_id,
        is_local,
        sandbox_policy_hash,
    } = host.registration_context(source, model)?;
    host.register(Registration {
        project_id,
        machine_id,
        source,
        model: model.map(str::to_owned),
        is_local,
        chat_mode: chat_mode.map(str::to_owned),
        sandbox_enabled: false,
        sandbox_policy_hash,
    })
    .await
}

fn validation(errors: Vec<Value>) -> Box<Response<Body>> {
    Box::new(detail(
        StatusCode::UNPROCESSABLE_ENTITY,
        Value::Array(errors),
    ))
}

fn detail(status: StatusCode, value: Value) -> Response<Body> {
    json_response(status, json!({"detail": value}))
}

fn json_response(status: StatusCode, value: Value) -> Response<Body> {
    let mut response = Response::new(Body::from(value.to_string()));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}
