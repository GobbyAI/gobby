//! Memory mutation handlers.

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header::CONTENT_TYPE, request::Parts},
    response::{IntoResponse, Response},
    routing::{post, put},
};
use gobby_core::{
    admission::{self, Refusal},
    project::PERSONAL_PROJECT_ID,
};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{PREFIX, StoreState, error, internal_error, unavailable};
use crate::{
    mark_due::Scheduled,
    store::{MemoryStore, MemoryType, StoreError},
    write::{
        policy::{MAX_SUPERSEDES, ScopeError, WriteScope, over_content_cap},
        projection,
        store::{Change, NewMemory, Stale},
    },
};

type WriteReply = Result<Response, Failure>;

enum Failure {
    Refused(Refusal),
    Reply(StatusCode, Json<Value>),
}

impl From<(StatusCode, Json<Value>)> for Failure {
    fn from((status, body): (StatusCode, Json<Value>)) -> Self {
        Self::Reply(status, body)
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        match self {
            Self::Refused(refusal) => refusal.into_response(),
            Self::Reply(status, body) => (status, body).into_response(),
        }
    }
}

pub(super) fn router() -> Router<StoreState> {
    Router::new()
        .route(PREFIX, post(create))
        .route("/api/memories/{memory_id}", put(update).delete(delete))
        .route("/api/memories/{memory_id}/restore", post(restore))
        .route("/api/memories/{memory_id}/promote", post(promote))
        .route("/api/memories/{memory_id}/demote", post(demote))
        .route("/api/memories/{memory_id}/move", post(move_project))
}

async fn create(State(state): State<StoreState>, parts: Parts, body: Bytes) -> WriteReply {
    let scope = scope(&parts)?;
    let mut fields = Fields::required(&parts.headers, &body)?;
    let content = fields.required_text("content", None);
    let rationale = fields.required_text("rationale", Some(500));
    let source_task_id = fields.optional_text("source_task_id");
    let created_by_agent = fields.optional_text("created_by_agent");
    let memory_type = fields.defaulted("memory_type", MemoryType::Fact, Fields::memory_type);
    let project_id = fields.optional_text("project_id");
    let is_global = fields.defaulted("is_global", false, Fields::boolean);
    let source_type = fields.defaulted("source_type", "user".to_owned(), Fields::text);
    let source_session_id = fields.optional_text("source_session_id");
    let tags = fields.optional("tags", Fields::texts);
    let supersedes = fields.supersedes();
    fields.finish()?;

    // An empty project selects the default, as Python's `or` does.
    let project_id = match (project_id.filter(|id| !id.is_empty()), scope.owner()) {
        (Some(id), _) if !scope.may_target(&id) => return Err(forbidden()),
        (_, Some(owner)) => owner.to_string(),
        (Some(id), None) => id,
        (None, None) => PERSONAL_PROJECT_ID.to_owned(),
    };
    if !scope.may_claim_session(source_session_id.as_deref()) {
        return Err(forbidden());
    }
    // Python answers every create failure past validation with a 500.
    if over_content_cap(&content).is_some() {
        return Err(internal_error().into());
    }
    let new = NewMemory {
        content,
        project_id,
        is_global,
        memory_type,
        source_type,
        source_session_id,
        rationale,
        source_task_id,
        created_by_agent,
        tags: tags.unwrap_or_default(),
        supersedes,
    };
    detached(async move {
        let store = started(&state)?;
        let created = store.create(&new).await.map_err(|error| {
            log::error!("Failed to create memory: {error}");
            internal_error()
        })?;
        for id in &new.supersedes {
            projection::purge_hidden(store, *id).await;
        }
        let wake = store.mark_due_wake(&created.record, created.wake_outcome());
        let mut record = created.record;
        if !created.deduped {
            projection::reconcile(store, &mut record, None, false).await;
        }
        wake.and_then(Scheduled::start);
        Ok((StatusCode::CREATED, Json(record)).into_response())
    })
    .await
}

async fn update(
    State(state): State<StoreState>,
    Path(raw_id): Path<String>,
    parts: Parts,
    body: Bytes,
) -> WriteReply {
    let scope = scope(&parts)?;
    let id = parse_id(&raw_id)?;
    let mut fields = Fields::required(&parts.headers, &body)?;
    let content = fields.optional_text("content");
    let tags = fields.optional("tags", Fields::texts);
    let memory_type = fields.optional("memory_type", Fields::memory_type);
    fields.finish()?;
    if let Some(message) = content.as_deref().and_then(over_content_cap) {
        return Err(error(StatusCode::NOT_FOUND, &message).into());
    }
    let change = Change::Update {
        content,
        tags,
        memory_type,
        rationale: None,
    };
    apply(state, raw_id, id, scope, change).await
}

async fn restore(
    State(state): State<StoreState>,
    Path(raw_id): Path<String>,
    parts: Parts,
) -> WriteReply {
    let scope = scope(&parts)?;
    let id = parse_id(&raw_id)?;
    apply(state, raw_id, id, scope, Change::Restore).await
}

async fn promote(
    State(state): State<StoreState>,
    Path(raw_id): Path<String>,
    parts: Parts,
    body: Bytes,
) -> WriteReply {
    let scope = scope(&parts)?;
    let id = parse_id(&raw_id)?;
    if let Some(mut fields) = Fields::optional_body(&parts.headers, &body)? {
        fields.forbid_all();
        fields.finish()?;
    }
    apply(state, raw_id, id, scope, Change::SetGlobal(true)).await
}

async fn demote(
    State(state): State<StoreState>,
    Path(raw_id): Path<String>,
    parts: Parts,
) -> WriteReply {
    let scope = scope(&parts)?;
    let id = parse_id(&raw_id)?;
    apply(state, raw_id, id, scope, Change::SetGlobal(false)).await
}

async fn move_project(
    State(state): State<StoreState>,
    Path(raw_id): Path<String>,
    parts: Parts,
    body: Bytes,
) -> WriteReply {
    let scope = scope(&parts)?;
    let id = parse_id(&raw_id)?;
    let mut fields = Fields::required(&parts.headers, &body)?;
    let project_id = fields.required_text("new_project_id", None);
    fields.finish()?;
    if !scope.may_target(&project_id) {
        // A memory the caller does not own stays concealed, whatever the target is.
        return Err(
            match started(&state)?.is_owned_by(id, scope.owner()).await {
                Ok(true) => forbidden(),
                Ok(false) => failure(&raw_id, &StoreError::NotFound),
                Err(error) => failure(&raw_id, &error),
            },
        );
    }
    apply(state, raw_id, id, scope, Change::Move(project_id)).await
}

async fn delete(
    State(state): State<StoreState>,
    Path(raw_id): Path<String>,
    parts: Parts,
) -> WriteReply {
    let scope = scope(&parts)?;
    let id = parse_id(&raw_id)?;
    detached(async move {
        let store = started(&state)?;
        let previous = match store.delete(id, scope.owner()).await {
            Ok(previous) => previous,
            Err(StoreError::NotFound) => {
                return Err(error(StatusCode::NOT_FOUND, "Memory not found").into());
            }
            Err(error) => return Err(failure(&raw_id, &error)),
        };
        projection::purge_deleted(store, id, &previous).await;
        Ok(Json(json!({"deleted": true, "id": raw_id})).into_response())
    })
    .await
}

async fn apply(
    state: StoreState,
    raw_id: String,
    id: Uuid,
    scope: WriteScope,
    change: Change,
) -> WriteReply {
    detached(async move {
        let store = started(&state)?;
        let changed = store
            .change(id, scope.owner(), &change)
            .await
            .map_err(|error| failure(&raw_id, &error))?;
        let mut record = changed.record;
        match changed.stale {
            Stale::Nothing => {}
            Stale::Payload => projection::reconcile(store, &mut record, None, true).await,
            Stale::Everything => {
                projection::reconcile(store, &mut record, Some(&changed.previous), false).await;
            }
        }
        if matches!(change, Change::Restore) {
            // Python answers a restore with the row as it is after the projections ran.
            record = store
                .get(&id.to_string(), None)
                .await
                .map_err(|error| failure(&raw_id, &error))?
                .ok_or_else(|| error(StatusCode::NOT_FOUND, "Memory not found"))?;
        }
        Ok(Json(record).into_response())
    })
    .await
}

/// Finish a write after its client disconnects, so that a committed row still gets its
/// projections.
async fn detached(work: impl Future<Output = WriteReply> + Send + 'static) -> WriteReply {
    tokio::spawn(work)
        .await
        .unwrap_or_else(|_| Err(internal_error().into()))
}

fn started(state: &StoreState) -> Result<&MemoryStore, Failure> {
    state.get().ok_or_else(|| unavailable().into())
}

fn scope(parts: &Parts) -> Result<WriteScope, Failure> {
    WriteScope::of(admission::of(parts)).map_err(|refused| match refused {
        ScopeError::Refused(refusal) => Failure::Refused(refusal),
        ScopeError::Unauthenticated => {
            error(StatusCode::UNAUTHORIZED, "Authentication required").into()
        }
        ScopeError::Forbidden => forbidden(),
    })
}

fn parse_id(raw_id: &str) -> Result<Uuid, Failure> {
    Uuid::parse_str(raw_id).map_err(|_| error(StatusCode::BAD_REQUEST, "Invalid memory ID").into())
}

fn forbidden() -> Failure {
    error(
        StatusCode::FORBIDDEN,
        "Caller cannot write outside its project or session",
    )
    .into()
}

fn failure(raw_id: &str, cause: &StoreError) -> Failure {
    match cause {
        StoreError::NotFound => error(StatusCode::NOT_FOUND, &format!("Memory {raw_id} not found")),
        StoreError::Rejected(message) => error(StatusCode::NOT_FOUND, message),
        cause => {
            log::error!("Memory write failed: {cause}");
            internal_error()
        }
    }
    .into()
}

/// A JSON body validated field by field, with the errors FastAPI reports for it.
struct Fields {
    body: Map<String, Value>,
    errors: Vec<Value>,
}

impl Fields {
    fn required(headers: &HeaderMap, bytes: &Bytes) -> Result<Self, Failure> {
        Self::optional_body(headers, bytes)?.ok_or_else(|| {
            unprocessable(vec![json!({
                "type": "missing", "loc": ["body"], "msg": "Field required", "input": null
            })])
        })
    }

    /// `None` when there is no body or it is null.
    fn optional_body(headers: &HeaderMap, bytes: &Bytes) -> Result<Option<Self>, Failure> {
        if bytes.is_empty() {
            return Ok(None);
        }
        // A body is parsed only when its declared type is JSON, as FastAPI's strict mode requires.
        let is_json = headers
            .get(CONTENT_TYPE)
            .is_some_and(|value| admission::json_media_type(value.as_bytes()));
        let body = if is_json {
            let text = admission::json_text(bytes).ok_or_else(|| {
                error(
                    StatusCode::BAD_REQUEST,
                    "There was an error parsing the body",
                )
            })?;
            serde_json::from_str(&text).map_err(|cause| {
                unprocessable(vec![json!({
                    "type": "json_invalid", "loc": ["body", error_position(&text, &cause)],
                    "msg": "JSON decode error", "input": {}, "ctx": {"error": "Invalid JSON"}
                })])
            })?
        } else {
            Value::String(String::from_utf8_lossy(bytes).into_owned())
        };
        match body {
            Value::Null => Ok(None),
            Value::Object(body) => Ok(Some(Self {
                body,
                errors: Vec::new(),
            })),
            input => Err(unprocessable(vec![json!({
                "type": "model_attributes_type", "loc": ["body"], "input": input,
                "msg": "Input should be a valid dictionary or object to extract fields from"
            })])),
        }
    }

    fn finish(self) -> Result<(), Failure> {
        if self.errors.is_empty() {
            Ok(())
        } else {
            Err(unprocessable(self.errors))
        }
    }

    fn reject(&mut self, loc: Value, kind: &str, msg: &str, input: Value, ctx: Option<Value>) {
        let mut error = json!({"type": kind, "loc": loc, "msg": msg, "input": input});
        if let Some(ctx) = ctx {
            error["ctx"] = ctx;
        }
        self.errors.push(error);
    }

    fn forbid_all(&mut self) {
        for (name, input) in std::mem::take(&mut self.body) {
            self.reject(
                json!(["body", name]),
                "extra_forbidden",
                "Extra inputs are not permitted",
                input,
                None,
            );
        }
    }

    /// The text, or an empty string after recording why it is invalid.
    fn required_text(&mut self, name: &str, max: Option<usize>) -> String {
        let Some(input) = self.body.get(name).cloned() else {
            let body = Value::Object(self.body.clone());
            self.reject(
                json!(["body", name]),
                "missing",
                "Field required",
                body,
                None,
            );
            return String::new();
        };
        let Some(text) = self.text(json!(["body", name]), input) else {
            return String::new();
        };
        if let Some(max) = max {
            let length = text.chars().count();
            let (kind, msg, ctx) = if length == 0 {
                (
                    "string_too_short",
                    "String should have at least 1 character".to_owned(),
                    json!({"min_length": 1}),
                )
            } else if length > max {
                (
                    "string_too_long",
                    format!("String should have at most {max} characters"),
                    json!({"max_length": max}),
                )
            } else {
                return text;
            };
            self.reject(json!(["body", name]), kind, &msg, json!(text), Some(ctx));
        }
        text
    }

    fn optional_text(&mut self, name: &str) -> Option<String> {
        self.optional(name, Self::text)
    }

    /// A field where null means absent.
    fn optional<T>(
        &mut self,
        name: &str,
        parse: fn(&mut Self, Value, Value) -> Option<T>,
    ) -> Option<T> {
        let input = self
            .body
            .get(name)
            .filter(|value| !value.is_null())?
            .clone();
        parse(self, json!(["body", name]), input)
    }

    /// A field with a default, where null is invalid.
    fn defaulted<T>(
        &mut self,
        name: &str,
        default: T,
        parse: fn(&mut Self, Value, Value) -> Option<T>,
    ) -> T {
        match self.body.get(name).cloned() {
            Some(input) => parse(self, json!(["body", name]), input).unwrap_or(default),
            None => default,
        }
    }

    fn text(&mut self, loc: Value, input: Value) -> Option<String> {
        match input {
            Value::String(text) => Some(text),
            input => {
                self.reject(
                    loc,
                    "string_type",
                    "Input should be a valid string",
                    input,
                    None,
                );
                None
            }
        }
    }

    fn texts(&mut self, loc: Value, input: Value) -> Option<Vec<String>> {
        let Value::Array(items) = input else {
            self.reject(
                loc,
                "list_type",
                "Input should be a valid list",
                input,
                None,
            );
            return None;
        };
        items
            .into_iter()
            .enumerate()
            .map(|(index, item)| self.text(json!([loc[0], loc[1], index]), item))
            // Every invalid item is reported, so this cannot stop at the first one.
            .collect::<Vec<_>>()
            .into_iter()
            .collect()
    }

    /// The JSON forms Pydantic reads as a boolean.
    fn boolean(&mut self, loc: Value, input: Value) -> Option<bool> {
        let parsed = match &input {
            Value::Bool(value) => Some(*value),
            Value::Number(number) => match number.as_f64() {
                Some(0.0) => Some(false),
                Some(1.0) => Some(true),
                _ => None,
            },
            Value::String(text) => match text.to_ascii_lowercase().as_str() {
                "0" | "off" | "f" | "false" | "n" | "no" => Some(false),
                "1" | "on" | "t" | "true" | "y" | "yes" => Some(true),
                _ => None,
            },
            _ => {
                let msg = "Input should be a valid boolean";
                self.reject(loc, "bool_type", msg, input, None);
                return None;
            }
        };
        if parsed.is_none() {
            let msg = "Input should be a valid boolean, unable to interpret input";
            self.reject(loc, "bool_parsing", msg, input, None);
        }
        parsed
    }

    fn memory_type(&mut self, loc: Value, input: Value) -> Option<MemoryType> {
        let parsed = serde_json::from_value(input.clone()).ok();
        if parsed.is_none() {
            let expected = "'fact', 'preference', 'pattern' or 'context'";
            let msg = format!("Input should be {expected}");
            self.reject(
                loc,
                "enum",
                &msg,
                input,
                Some(json!({"expected": expected})),
            );
        }
        parsed
    }

    fn supersedes(&mut self) -> Vec<Uuid> {
        let Some(raw_ids) = self.optional("supersedes", Self::texts) else {
            return Vec::new();
        };
        let mut ids = Vec::new();
        let mut problem = None;
        for raw_id in &raw_ids {
            match Uuid::parse_str(raw_id) {
                Ok(id) if ids.contains(&id) => {}
                Ok(id) => ids.push(id),
                Err(_) => {
                    problem = Some(format!("Invalid supersedes memory id: '{raw_id}'"));
                    break;
                }
            }
        }
        if problem.is_none() && ids.len() > MAX_SUPERSEDES {
            problem = Some(format!(
                "supersedes accepts at most {MAX_SUPERSEDES} unique memory ids"
            ));
        }
        if let Some(problem) = problem {
            self.reject(
                json!(["body", "supersedes"]),
                "value_error",
                &format!("Value error, {problem}"),
                json!(raw_ids),
                Some(json!({"error": {}})),
            );
        }
        ids
    }
}

/// The character offset in the document where serde_json stopped. Python can stop elsewhere,
/// for example at the start of an unterminated string.
fn error_position(text: &str, cause: &serde_json::Error) -> usize {
    let line_start: usize = text
        .split_inclusive('\n')
        .take(cause.line().saturating_sub(1))
        .map(str::len)
        .sum();
    let stopped = line_start + cause.column().saturating_sub(1);
    text.char_indices()
        .take_while(|(index, _)| *index < stopped)
        .count()
}

fn unprocessable(errors: Vec<Value>) -> Failure {
    Failure::Reply(
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({"detail": errors})),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::to_bytes, http::Request};
    use gobby_core::admission::{Admission, Caller};

    /// What create answers before its store starts, so a body it accepts gets a 503.
    async fn post(content_type: Option<&str>, body: impl Into<Bytes>) -> (StatusCode, Value) {
        let mut request = Request::new(());
        request
            .extensions_mut()
            .insert(Admission::Admitted(Caller::BreakGlass));
        if let Some(value) = content_type {
            request
                .headers_mut()
                .insert(CONTENT_TYPE, value.parse().unwrap());
        }
        let (parts, ()) = request.into_parts();
        let response = create(State(StoreState::default()), parts, body.into())
            .await
            .into_response();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    // The expected replies are the installed FastAPI's for the same bytes.
    #[tokio::test]
    async fn bodies_are_decoded_as_fastapi_decodes_them() {
        const JSON: Option<&str> = Some("application/json");
        let valid = r#"{"content":"x","rationale":"y"}"#;
        let utf16: Vec<u8> = std::iter::once(0xfeff)
            .chain(valid.encode_utf16())
            .flat_map(u16::to_le_bytes)
            .collect();
        for accepted in [
            valid.as_bytes().to_vec(),
            format!("\u{feff}{valid}").into_bytes(),
            utf16,
        ] {
            let (status, _) = post(JSON, accepted).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        }

        let undecodable = b"{\"content\":\"\xff\",\"rationale\":\"y\"}".to_vec();
        assert_eq!(
            post(JSON, undecodable).await,
            (
                StatusCode::BAD_REQUEST,
                json!({"detail": "There was an error parsing the body"})
            )
        );

        // Only a declared JSON type is parsed, so a missing one is refused too.
        for content_type in [None, Some("text/plain")] {
            let (status, reply) = post(content_type, valid).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(reply["detail"][0]["type"], "model_attributes_type");
            assert_eq!(reply["detail"][0]["input"], valid);
        }
    }

    #[tokio::test]
    async fn malformed_json_is_located_in_the_whole_document() {
        for (body, position) in [
            ("{\n  broken\n}", 4),
            ("{\"content\":\"\u{e9}\",\n broken}", 17),
        ] {
            let (status, reply) = post(Some("application/json"), body).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            let error = &reply["detail"][0];
            assert_eq!(error["type"], "json_invalid");
            assert_eq!(error["msg"], "JSON decode error");
            assert_eq!(error["loc"], json!(["body", position]));
        }
    }
}
