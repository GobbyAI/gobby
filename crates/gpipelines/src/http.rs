//! Dormant HTTP surfaces for pipeline definitions and executions.

mod definition_actions;
pub mod executions;

use std::borrow::Cow;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::FromRequest;
use axum::http::header::CONTENT_TYPE;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode};
use axum::routing::any;
use chrono::{DateTime, SecondsFormat, Utc};
use gobby_core::admission::{
    self, Admission, BROWSER_PROJECT_MISMATCH, BrowserScope, Caller, ListScope, ObjectScope,
    Refusal, scoped_get, scoped_list,
};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::json::Json;
use gobby_core::route_family::{BoxFut, RouteFamily};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::model::normalize;
use crate::store::{
    CreateDefinition, DefinitionPatch, DefinitionSource, ListDefinitions, PipelineDefinitionRow,
    PipelineStore,
};
use definition_actions::{Action, Templates};

pub const DEFINITIONS: &str = "/api/pipelines/definitions";
pub const UNDER_DEFINITIONS: &str = "/api/pipelines/definitions/{*rest}";

/// Observer for a committed pipeline definition mutation.
pub type DefinitionObserver = Arc<dyn Fn(&'static str, Uuid) + Send + Sync>;

/// The native pipeline definition routes.
#[derive(Clone)]
pub struct PipelineDefinitions {
    store: Arc<PipelineStore>,
    observer: DefinitionObserver,
    templates: Arc<Templates>,
}

impl PipelineDefinitions {
    /// Construct the dormant family.
    pub fn new(store: Arc<PipelineStore>, observer: DefinitionObserver) -> Self {
        Self {
            store,
            observer,
            templates: Arc::default(),
        }
    }

    /// Supply the bundled template bodies keyed by their declared names.
    pub fn with_templates(mut self, templates: impl IntoIterator<Item = (String, Value)>) -> Self {
        self.templates = Arc::new(templates.into_iter().collect());
        self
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
        let confined = admit(&parts)?;
        let value = match route {
            Route::List => self.list(&parts).await,
            Route::Get(id) => self.get(&parts, id, confined).await.map(definition),
            Route::Create => {
                let fields = Fields::read(Request::from_parts(parts, body)).await?;
                let row = self.store.create(fields.create()?).await.map_err(|err| {
                    if err.class() == DomainErrorClass::Conflict {
                        Error::detail(StatusCode::CONFLICT, err.message())
                    } else {
                        Error::internal()
                    }
                })?;
                (self.observer)("pipeline_created", row.id);
                Ok(definition(row))
            }
            Route::Update(raw_id) => {
                let raw_id = raw_id.to_owned();
                let fields = Fields::read(Request::from_parts(parts, body)).await?;
                let patch = fields.patch()?;
                let id = definition_id(&raw_id)?;
                let row = self
                    .store
                    .update_from_http(id, patch)
                    .await
                    .map_err(|err| {
                        if err.class() == DomainErrorClass::Validation {
                            Error::detail(StatusCode::BAD_REQUEST, err.message())
                        } else {
                            Error::lookup(&err)
                        }
                    })?;
                (self.observer)("pipeline_updated", id);
                Ok(definition(row))
            }
            Route::Toggle(raw_id) => {
                let id = definition_id(raw_id)?;
                let row = self
                    .store
                    .toggle_enabled(id)
                    .await
                    .map_err(|err| Error::lookup(&err))?;
                (self.observer)("pipeline_updated", id);
                Ok(definition(row))
            }
            Route::Delete(raw_id) => {
                let id = definition_id(raw_id)?;
                let deleted = self.store.delete(id).await.map_err(|_| Error::internal())?;
                if !deleted {
                    return Err(Error::detail(StatusCode::NOT_FOUND, "Definition not found"));
                }
                (self.observer)("pipeline_deleted", id);
                Ok(json!({"status": "success", "deleted": true}))
            }
            Route::Restore(raw_id) => {
                let id = definition_id(raw_id)?;
                let row = self
                    .store
                    .restore(id)
                    .await
                    .map_err(|err| Error::lookup(&err))?;
                (self.observer)("pipeline_updated", id);
                Ok(definition(row))
            }
            Route::Action(action) => {
                return self.execute_action(action, parts, body, confined).await;
            }
        }?;
        Ok(respond(StatusCode::OK, &value))
    }

    async fn list(&self, parts: &Parts) -> Result<Value, Error> {
        let query: HashMap<_, _> = query_pairs(parts).collect();
        let enabled = query_bool(&query, "enabled")?;
        let include_deleted = query_bool(&query, "include_deleted")?.unwrap_or_default();
        let rows = scoped_list(parts, |scope| async move {
            let project = match &scope {
                ListScope::All => query.get("project_id").map(Cow::as_ref),
                ListScope::Project(project) => Some(project.as_str()),
            };
            let project_id = project
                .map(Uuid::parse_str)
                .transpose()
                .map_err(DomainError::internal)?;
            self.store
                .list(ListDefinitions {
                    project_id,
                    enabled,
                    include_deleted,
                    ..ListDefinitions::default()
                })
                .await
                .map(|rows| rows.into_iter().map(scoped_row).collect())
        })
        .await
        .map_err(|refusal| {
            if refusal.status == StatusCode::INTERNAL_SERVER_ERROR {
                Error::internal()
            } else {
                Error::Admission(refusal)
            }
        })?;
        let definitions: Vec<_> = rows
            .into_iter()
            .map(|row| {
                let row = row.into_inner();
                let drift = self.templates.has_drift(&row);
                let mut value = row_json(row);
                value["has_template_update"] = json!(drift);
                value
            })
            .collect();
        Ok(json!({"status": "success", "count": definitions.len(), "definitions": definitions}))
    }

    async fn get(
        &self,
        parts: &Parts,
        raw_id: &str,
        confined: bool,
    ) -> Result<PipelineDefinitionRow, Error> {
        if confined {
            scoped_get(parts, || async {
                let id = Uuid::parse_str(raw_id).ok();
                match id {
                    Some(id) => self
                        .store
                        .get(id, false)
                        .await
                        .map(|row| Some(scoped_row(row))),
                    None => Ok(None),
                }
            })
            .await
            .map(|row| row.into_inner())
            .map_err(Error::Admission)
        } else {
            self.store
                .get(definition_id(raw_id)?, false)
                .await
                .map_err(|err| Error::lookup(&err))
        }
    }
}

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for PipelineDefinitions {
    fn name(&self) -> &'static str {
        "pipelines"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[DEFINITIONS]
    }

    fn router(&self) -> Router<S> {
        let family = self.clone();
        let serve = move |request: Request<Body>| {
            let family = family.clone();
            async move { family.answer(request).await }
        };
        Router::new()
            .route(DEFINITIONS, any(serve.clone()))
            .route(UNDER_DEFINITIONS, any(serve))
    }

    fn claims(&self, parts: &Parts) -> bool {
        claims(&parts.method, parts.uri.path())
    }

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        Some(self)
    }

    fn serve_claim<'a>(
        &'a self,
        _state: &'a S,
        _peer: SocketAddr,
        request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        Box::pin(async move {
            if !claims(request.method(), request.uri().path()) {
                return Ok(request);
            }
            Err(self.answer(request).await)
        })
    }
}

impl BrowserScope for PipelineDefinitions {
    fn object_scope(&self, method: &Method, path: &str) -> Option<ObjectScope> {
        object_scope(method, path)
    }
}

pub fn claims(method: &Method, path: &str) -> bool {
    route(method, path).is_some()
}

pub fn object_scope(method: &Method, path: &str) -> Option<ObjectScope> {
    route(method, path).map(|route| match route {
        Route::List | Route::Get(_) | Route::Action(Action::Export) => ObjectScope::Object {
            kind: "pipeline_definition",
        },
        Route::Action(Action::Templates) => ObjectScope::ProjectSelector,
        _ => ObjectScope::Refuse,
    })
}

enum Route<'a> {
    List,
    Get(&'a str),
    Create,
    Update(&'a str),
    Toggle(&'a str),
    Delete(&'a str),
    Restore(&'a str),
    Action(Action),
}

fn route<'a>(method: &Method, path: &'a str) -> Option<Route<'a>> {
    let rest = path.strip_prefix(DEFINITIONS)?;
    if rest.is_empty() {
        return match *method {
            Method::GET => Some(Route::List),
            Method::POST => Some(Route::Create),
            _ => None,
        };
    }
    let (id, action) = definition_segments(path)?;
    match (method, action) {
        (&Method::GET, "") if id == "templates" => Some(Route::Action(Action::Templates)),
        (&Method::POST, "") if id == "import" => Some(Route::Action(Action::Import)),
        (&Method::GET, "") => Some(Route::Get(id)),
        (&Method::PUT, "") => Some(Route::Update(id)),
        (&Method::DELETE, "") => Some(Route::Delete(id)),
        (&Method::PUT, "toggle") => Some(Route::Toggle(id)),
        (&Method::POST, "restore") => Some(Route::Restore(id)),
        (&Method::GET, "export") => Some(Route::Action(Action::Export)),
        (&Method::POST, "duplicate") => Some(Route::Action(Action::Duplicate)),
        (&Method::POST, "move-to-project") => Some(Route::Action(Action::MoveToProject)),
        (&Method::POST, "move-to-global") => Some(Route::Action(Action::MoveToGlobal)),
        (&Method::POST, "restore-from-template") => Some(Route::Action(Action::RestoreTemplate)),
        _ => None,
    }
}

fn definition_segments(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix(DEFINITIONS)?.strip_prefix('/')?;
    let (id, action) = rest.split_once('/').unwrap_or((rest, ""));
    (!id.is_empty() && !rest.ends_with('/')).then_some((id, action))
}

fn admit(parts: &Parts) -> Result<bool, Error> {
    let refuse = |status, code| Error::Admission(Refusal::new(status, Some(code)));
    match admission::of(parts) {
        Admission::Rejected(refusal) => Err(Error::Admission(refusal.clone())),
        Admission::Unauthenticated => Err(refuse(StatusCode::UNAUTHORIZED, "missing_auth")),
        Admission::Admitted(Caller::AgentRenewal(_)) => {
            Err(refuse(StatusCode::UNAUTHORIZED, "capability_expired"))
        }
        Admission::Admitted(Caller::RuntimeGrant(_)) => {
            Err(refuse(StatusCode::UNAUTHORIZED, "route_not_permitted"))
        }
        Admission::Admitted(Caller::BrowserConfined(confinement)) => {
            if !admission::browser_route_allowed(&parts.method, parts.uri.path()) {
                return Err(refuse(StatusCode::FORBIDDEN, "browser_authority_refused"));
            }
            if query_pairs(parts).any(|(field, value)| {
                matches!(field.as_ref(), "project_id" | "projectId")
                    && value != confinement.project_id
            }) {
                return Err(Error::Admission(Refusal {
                    status: StatusCode::FORBIDDEN,
                    code: None,
                    message: Cow::Borrowed(BROWSER_PROJECT_MISMATCH),
                }));
            }
            Ok(true)
        }
        Admission::Admitted(_) => Ok(false),
    }
}

fn query_pairs(parts: &Parts) -> impl Iterator<Item = (Cow<'_, str>, Cow<'_, str>)> {
    url::form_urlencoded::parse(parts.uri.query().unwrap_or_default().as_bytes())
}

fn query_bool(
    query: &HashMap<Cow<'_, str>, Cow<'_, str>>,
    field: &str,
) -> Result<Option<bool>, Error> {
    query
        .get(field)
        .map(|raw| {
            bool_word(raw).ok_or_else(|| {
                Error::issue(
                    "bool_parsing",
                    json!(["query", field]),
                    BOOL_PARSING,
                    json!(raw),
                )
            })
        })
        .transpose()
}

const BOOL_PARSING: &str = "Input should be a valid boolean, unable to interpret input";

fn bool_word(raw: &str) -> Option<bool> {
    match raw.to_ascii_lowercase().as_str() {
        "1" | "on" | "t" | "true" | "y" | "yes" => Some(true),
        "0" | "off" | "f" | "false" | "n" | "no" => Some(false),
        _ => None,
    }
}

fn definition_id(raw: &str) -> Result<Uuid, Error> {
    Uuid::parse_str(raw).map_err(|_| {
        Error::detail(
            StatusCode::NOT_FOUND,
            format!("Pipeline definition {raw} not found"),
        )
    })
}

fn scoped_row(row: PipelineDefinitionRow) -> (PipelineDefinitionRow, Option<String>) {
    let project = row.project_id.map(|id| id.to_string());
    (row, project)
}

fn definition(row: PipelineDefinitionRow) -> Value {
    json!({"status": "success", "definition": row_json(row)})
}

pub fn row_json(row: PipelineDefinitionRow) -> Value {
    let source = match row.source {
        DefinitionSource::Installed => "installed",
        DefinitionSource::Custom => "custom",
        DefinitionSource::Project => "project",
    };
    json!({
        "id": row.id.to_string(),
        "name": row.name,
        "kind": "pipeline",
        "description": row.description,
        "version": row.version,
        "enabled": row.enabled,
        "source": source,
        "tags": row.tags,
        "project_id": row.project_id.map(|id| id.to_string()),
        "definition_json": dump_json(&row.definition_json),
        "canvas_json": row.canvas_json.as_ref().map(dump_json),
        "created_at": iso(row.created_at),
        "updated_at": iso(row.updated_at),
        "deleted_at": row.deleted_at.map(iso),
    })
}

fn dump_json(value: &Value) -> String {
    gobby_runtime::json::dumps(&Json::from(value))
}

pub(crate) fn iso(time: DateTime<Utc>) -> String {
    let format = if time.timestamp_subsec_micros() == 0 {
        SecondsFormat::Secs
    } else {
        SecondsFormat::Micros
    };
    time.to_rfc3339_opts(format, false)
}

struct Fields(Map<String, Value>);

impl Fields {
    async fn read(request: Request<Body>) -> Result<Self, Error> {
        let json_body = is_json(request.headers());
        // Bytes uses Axum's existing 2 MiB default request body budget.
        let bytes = Bytes::from_request(request, &()).await.map_err(|_| {
            Error::detail(
                StatusCode::BAD_REQUEST,
                "There was an error parsing the body",
            )
        })?;
        Self::parse(&bytes, json_body)
    }

    fn parse(bytes: &[u8], json_body: bool) -> Result<Self, Error> {
        let value = if bytes.is_empty() {
            Value::Null
        } else if json_body {
            serde_json::from_slice(bytes).map_err(|err| {
                if err.is_io() || std::str::from_utf8(bytes).is_err() {
                    return Error::detail(
                        StatusCode::BAD_REQUEST,
                        "There was an error parsing the body",
                    );
                }
                let detail = json!([{
                    "type": "json_invalid",
                    "loc": ["body", err.column().saturating_sub(1)],
                    "msg": "JSON decode error",
                    "input": {},
                    "ctx": {"error": err.to_string()},
                }]);
                Error::Detail(StatusCode::UNPROCESSABLE_ENTITY, detail)
            })?
        } else {
            Value::String(String::from_utf8_lossy(bytes).into_owned())
        };
        match value {
            Value::Object(fields) => Ok(Self(fields)),
            Value::Null => Err(Error::issue(
                "missing",
                json!(["body"]),
                "Field required",
                Value::Null,
            )),
            other => Err(Error::issue(
                "model_attributes_type",
                json!(["body"]),
                "Input should be a valid dictionary or object to extract fields from",
                other,
            )),
        }
    }

    fn create(&self) -> Result<CreateDefinition, Error> {
        let name = self.required_text("name")?;
        let raw = self.required_text("definition_json")?;
        let project = self.text("project_id", true)?;
        let description = self.text("description", true)?.map(str::to_owned);
        let version = self.text("version", false)?.unwrap_or("1.0");
        let enabled = self.enabled(false)?.unwrap_or(true);
        let canvas_json = self
            .text("canvas_json", true)?
            .map(|raw| Value::String(raw.into()));
        let source = match self.text("source", false)?.unwrap_or("custom") {
            "custom" => DefinitionSource::Custom,
            "installed" => DefinitionSource::Installed,
            "project" => DefinitionSource::Project,
            raw => {
                let detail = json!([{
                    "type": "literal_error",
                    "loc": ["body", "source"],
                    "msg": "Input should be 'installed', 'custom' or 'project'",
                    "input": raw,
                    "ctx": {"expected": "'installed', 'custom' or 'project'"},
                }]);
                return Err(Error::Detail(StatusCode::UNPROCESSABLE_ENTITY, detail));
            }
        };
        let mut tags = self.tags()?;
        if project.is_some() && source == DefinitionSource::Installed {
            return Err(Error::detail(
                StatusCode::BAD_REQUEST,
                "Project installed pipelines are owned by workflow files; use source=custom",
            ));
        }
        let definition_json = parse_definition(Some(raw)).map_err(|message| {
            Error::detail(
                StatusCode::BAD_REQUEST,
                format!("Invalid definition_json: {message}"),
            )
        })?;
        let project_id = project
            .map(Uuid::parse_str)
            .transpose()
            .map_err(|_| Error::internal())?;
        if let Some(tags) = &mut tags {
            tags.retain(|tag| tag != PipelineStore::OWNERSHIP_TAG);
        }
        Ok(CreateDefinition {
            project_id,
            name: name.into(),
            description,
            enabled,
            version: version.into(),
            definition_json,
            canvas_json,
            source,
            tags,
        })
    }

    fn patch(&self) -> Result<DefinitionPatch, Error> {
        let name = self.text("name", true)?.map(str::to_owned);
        let raw_definition = self.text("definition_json", true)?;
        let description = self.text("description", true)?.map(str::to_owned);
        let version = self.text("version", true)?.map(str::to_owned);
        let enabled = self.enabled(true)?;
        let canvas = self
            .text("canvas_json", true)?
            .map(|raw| Value::String(raw.into()));
        let tags = self.tags()?;

        let definition_json = self
            .0
            .contains_key("definition_json")
            .then(|| parse_definition(raw_definition))
            .transpose()
            .map_err(|message| Error::detail(StatusCode::BAD_REQUEST, message))?;
        let patch = DefinitionPatch {
            name,
            description: self.0.contains_key("description").then_some(description),
            enabled,
            version,
            definition_json,
            canvas_json: self.0.contains_key("canvas_json").then_some(canvas),
            tags: self.0.contains_key("tags").then_some(tags),
        };
        if ["name", "version", "enabled"]
            .iter()
            .any(|field| self.0.get(*field).is_some_and(Value::is_null))
        {
            return Err(Error::internal());
        }
        if patch.name.is_none()
            && patch.description.is_none()
            && patch.enabled.is_none()
            && patch.version.is_none()
            && patch.definition_json.is_none()
            && patch.canvas_json.is_none()
            && patch.tags.is_none()
        {
            return Err(Error::detail(
                StatusCode::BAD_REQUEST,
                "No fields to update",
            ));
        }
        Ok(patch)
    }

    fn required_text(&self, field: &str) -> Result<&str, Error> {
        self.text(field, false)?.ok_or_else(|| {
            Error::issue(
                "missing",
                json!(["body", field]),
                "Field required",
                json!(self.0),
            )
        })
    }

    fn text(&self, field: &str, nullable: bool) -> Result<Option<&str>, Error> {
        match self.0.get(field) {
            None => Ok(None),
            Some(Value::Null) if nullable => Ok(None),
            Some(Value::String(raw)) => Ok(Some(raw)),
            Some(value) => Err(Error::issue(
                "string_type",
                json!(["body", field]),
                "Input should be a valid string",
                value.clone(),
            )),
        }
    }

    fn enabled(&self, nullable: bool) -> Result<Option<bool>, Error> {
        self.boolean("enabled", nullable)
    }

    fn boolean(&self, field: &str, nullable: bool) -> Result<Option<bool>, Error> {
        let Some(value) = self.0.get(field) else {
            return Ok(None);
        };
        let (kind, message) = match value {
            Value::Null if nullable => return Ok(None),
            Value::Bool(enabled) => return Ok(Some(*enabled)),
            Value::String(raw) => {
                if let Some(enabled) = bool_word(raw) {
                    return Ok(Some(enabled));
                }
                ("bool_parsing", BOOL_PARSING)
            }
            Value::Number(number) => match number.as_f64() {
                Some(0.0) => return Ok(Some(false)),
                Some(1.0) => return Ok(Some(true)),
                _ => ("bool_parsing", BOOL_PARSING),
            },
            _ => ("bool_type", "Input should be a valid boolean"),
        };
        Err(Error::issue(
            kind,
            json!(["body", field]),
            message,
            value.clone(),
        ))
    }

    fn tags(&self) -> Result<Option<Vec<String>>, Error> {
        match self.0.get("tags") {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Array(values)) => values
                .iter()
                .enumerate()
                .map(|(index, value)| {
                    value.as_str().map(str::to_owned).ok_or_else(|| {
                        Error::issue(
                            "string_type",
                            json!(["body", "tags", index]),
                            "Input should be a valid string",
                            value.clone(),
                        )
                    })
                })
                .collect::<Result<_, _>>()
                .map(Some),
            Some(value) => Err(Error::issue(
                "list_type",
                json!(["body", "tags"]),
                "Input should be a valid list",
                value.clone(),
            )),
        }
    }
}

fn is_json(headers: &HeaderMap) -> bool {
    let Some(value) = headers.get(CONTENT_TYPE) else {
        return true;
    };
    value.to_str().ok().is_some_and(|value| {
        let content_type = value
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        content_type
            .strip_prefix("application/")
            .is_some_and(|subtype| subtype == "json" || subtype.ends_with("+json"))
    })
}

fn parse_definition(raw: Option<&str>) -> Result<Value, String> {
    let value: Value = raw
        .map(serde_json::from_str)
        .transpose()
        .map_err(|err| err.to_string())?
        .unwrap_or(Value::Null);
    if !value.is_object() {
        return Err("definition_json must be a JSON object".into());
    }
    normalize(value.clone()).map_err(|err| err.message().to_owned())?;
    Ok(value)
}

enum Error {
    Admission(Refusal),
    Detail(StatusCode, Value),
}

impl Error {
    fn detail(status: StatusCode, message: impl Into<String>) -> Self {
        Self::Detail(status, Value::String(message.into()))
    }

    fn internal() -> Self {
        Self::detail(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error")
    }

    fn lookup(error: &DomainError) -> Self {
        if error.class() == DomainErrorClass::Missing {
            Self::detail(StatusCode::NOT_FOUND, error.message())
        } else {
            Self::internal()
        }
    }

    fn issue(kind: &str, loc: Value, message: &str, input: Value) -> Self {
        Self::Detail(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!([{
                "type": kind, "loc": loc, "msg": message, "input": input,
            }]),
        )
    }

    fn into_response(self) -> Response<Body> {
        match self {
            Self::Admission(refusal) => refusal.into_response(),
            Self::Detail(status, detail) => respond(status, &json!({"detail": detail})),
        }
    }
}

fn respond(status: StatusCode, value: &Value) -> Response<Body> {
    let mut response = Response::new(Body::from(value.to_string()));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}
