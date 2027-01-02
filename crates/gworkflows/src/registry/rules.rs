//! Native rule reads and authored-rule refusal checks.

use std::collections::BTreeSet;
use std::path::Path as FilePath;

use axum::RequestPartsExt;
use axum::body::{Body, to_bytes};
use axum::extract::{Path, Request};
use axum::http::header::CONTENT_TYPE;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, Response, StatusCode as Status};
use gobby_core::admission::{
    self, Admission, Caller, ListScope, Refusal, json_media_type, query_pairs,
};
use gobby_core::family::FamilyContext;
use gobby_core::postgres_pool::TransactionError;
use gobby_templates::rule_normalization::prepare_rule_definition_for_persist;
use gobby_templates::sync::variables::embedded_variable_template;
use serde_json::{Map, Value, json};

use crate::condition::ParseCause;
use crate::condition::regex_specs::{
    NativeCompiler, RegexAdmissionError, RegexRefusal, admit_definition_regexes,
};
use crate::condition::value::{CmpOp, Value as PyValue, compare, py_eq, truthy};
use crate::definitions::RuleDefinitionBody;
use crate::normalize::python_source::parse_expression;
use crate::templates::{Templates, ValidationRenderError};

use super::rule_store::{self, BodyFilter, RuleRow};
use super::{
    RuleServices, RuleServicesBag, template_update, validation, variable_store, variables, views,
};

pub(super) mod mutations;

/// The routes this slice serves.
#[derive(Clone, Copy)]
pub(crate) enum Route {
    Update,
    Toggle,
    BulkToggle,
    Groups,
    Tags,
    List,
    Audit,
    Import,
    VariablesList,
    VariableCreate,
    VariableWrite(VariableMutation),
    CheckCreate,
    Get,
    Delete,
}

#[derive(Clone, Copy)]
pub(crate) enum VariableMutation {
    Update,
    Toggle,
    Delete,
    Restore,
}

impl Route {
    pub(crate) fn matches(method: &Method, path: &str) -> Option<Self> {
        match (method, path) {
            (&Method::GET, "/api/rules/groups") => Some(Self::Groups),
            (&Method::GET, "/api/rules/tags") => Some(Self::Tags),
            (&Method::GET, "/api/rules") => Some(Self::List),
            (&Method::GET, "/api/rules/audit/entries") => Some(Self::Audit),
            (&Method::POST, "/api/rules/import") => Some(Self::Import),
            (&Method::GET, "/api/variables") => Some(Self::VariablesList),
            (&Method::POST, "/api/variables") => Some(Self::VariableCreate),
            (&Method::PUT, path) if path.strip_suffix("/toggle").is_some_and(variable_path) => {
                Some(Self::VariableWrite(VariableMutation::Toggle))
            }
            (&Method::POST, path)
                if path
                    .strip_suffix("/restore-from-template")
                    .is_some_and(variable_path) =>
            {
                Some(Self::VariableWrite(VariableMutation::Restore))
            }
            (&Method::PUT, path) if variable_path(path) => {
                Some(Self::VariableWrite(VariableMutation::Update))
            }
            (&Method::DELETE, path) if variable_path(path) => {
                Some(Self::VariableWrite(VariableMutation::Delete))
            }
            (&Method::POST, "/api/rules") => Some(Self::CheckCreate),
            (&Method::PUT, "/api/rules/bulk-toggle") => Some(Self::BulkToggle),
            (&Method::PUT, path) if path.strip_suffix("/toggle").is_some_and(named_path) => {
                Some(Self::Toggle)
            }
            (&Method::PUT, path) if named_path(path) => Some(Self::Update),
            // The `/detail` form reads a rule whose name a fixed route above would take.
            (&Method::GET, path) if path.strip_suffix("/detail").is_some_and(named_path) => {
                Some(Self::Get)
            }
            (&Method::GET, path) if named_path(path) => Some(Self::Get),
            (&Method::DELETE, path) if named_path(path) => Some(Self::Delete),
            _ => None,
        }
    }
}

fn named_path(path: &str) -> bool {
    path.strip_prefix("/api/rules/").is_some_and(single_segment)
}

fn variable_path(path: &str) -> bool {
    path.strip_prefix("/api/variables/")
        .is_some_and(single_segment)
}

fn single_segment(name: &str) -> bool {
    !name.is_empty() && !name.contains('/')
}

/// A refusal answer, boxed so every route `Result` stays small.
pub(super) type Refused = Box<Response<Body>>;

type Reply = Result<Response<Body>, Refused>;

fn json_response(status: Status, value: &Value) -> Response<Body> {
    let mut response = Response::new(Body::from(value.to_string()));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

fn detail(status: Status, message: impl Into<String>) -> Refused {
    Box::new(json_response(status, &json!({"detail": message.into()})))
}

fn internal_error() -> Refused {
    detail(Status::INTERNAL_SERVER_ERROR, "Internal server error")
}

fn lookup_refusal(refusal: Refusal) -> Refused {
    if refusal.status == Status::INTERNAL_SERVER_ERROR {
        internal_error()
    } else {
        Box::new(refusal.into_response())
    }
}

fn success(status: Status, mut fields: Map<String, Value>) -> Reply {
    fields.insert("status".into(), Value::from("success"));
    Ok(json_response(status, &Value::Object(fields)))
}

/// FastAPI's request-validation answer for one field.
fn unprocessable(location: &[&str], kind: &str, message: &str) -> Refused {
    Box::new(json_response(
        Status::UNPROCESSABLE_ENTITY,
        &json!({"detail": [{"type": kind, "loc": location, "msg": message}]}),
    ))
}

/// Serve one native rule request after gateway admission.
pub(crate) async fn serve(context: &FamilyContext, request: Request) -> Response<Body> {
    let (mut parts, body) = request.into_parts();
    let Some(route) = Route::matches(&parts.method, parts.uri.path()) else {
        return Refusal::not_found().into_response();
    };
    match admission::of(&parts) {
        Admission::Rejected(refusal) => return refusal.clone().into_response(),
        Admission::Unauthenticated => {
            return Refusal::new(Status::UNAUTHORIZED, Some("missing_auth")).into_response();
        }
        Admission::Admitted(_) => {}
    }
    let Some(services) = context.extension::<RuleServicesBag>() else {
        return *detail(Status::SERVICE_UNAVAILABLE, "Rule registry unavailable");
    };
    let reply = match route {
        Route::Groups => facets(&services.0, &parts, Facet::Groups).await,
        Route::Tags => facets(&services.0, &parts, Facet::Tags).await,
        Route::Audit => match require_operator(&parts) {
            Ok(()) => audit(&services.0, &Query::of(&parts)).await,
            Err(refusal) => Err(refusal),
        },
        Route::Import => match require_operator(&parts) {
            Ok(()) => import(&services.0, &parts, body).await,
            Err(refusal) => Err(refusal),
        },
        Route::List => {
            let query = Query::of(&parts);
            if query
                .0
                .iter()
                .any(|(key, value)| key == "view" && value == "export")
            {
                match require_operator(&parts) {
                    Ok(()) => export(&services.0, query.last("group")).await,
                    Err(refusal) => Err(refusal),
                }
            } else {
                list(context, &services.0, &parts, &query).await
            }
        }
        Route::VariablesList => list_variables(&services.0, &parts, &Query::of(&parts)).await,
        Route::VariableCreate => create_variable(&services.0, &parts, body).await,
        Route::VariableWrite(mutation) => {
            write_variable(&services.0, &mut parts, mutation, body).await
        }
        Route::CheckCreate => create(context, &services.0, &parts.headers, body).await,
        Route::Update | Route::Toggle | Route::BulkToggle | Route::Delete => {
            mutations::serve(&services.0, &mut parts, route, body).await
        }
        Route::Get => match parts.extract::<Path<String>>().await {
            Ok(Path(name)) => {
                get(
                    &services.0,
                    &parts,
                    &name,
                    Query::of(&parts).last("project_id"),
                )
                .await
            }
            Err(_) => Err(detail(Status::BAD_REQUEST, "Invalid rule name")),
        },
    };
    reply.unwrap_or_else(|response| *response)
}

fn require_operator(parts: &Parts) -> Result<(), Refused> {
    let refusal = match admission::of(parts) {
        Admission::Admitted(Caller::ApiKey { .. } | Caller::BreakGlass) => return Ok(()),
        Admission::Admitted(Caller::Browser { .. } | Caller::BrowserConfined(_)) => {
            Refusal::new(Status::FORBIDDEN, Some("browser_authority_refused"))
        }
        _ => Refusal::new(Status::UNAUTHORIZED, Some("route_not_permitted")),
    };
    Err(Box::new(refusal.into_response()))
}

async fn export(services: &RuleServices, group: Option<&str>) -> Reply {
    let filter = group
        .filter(|value| !value.is_empty())
        .map(BodyFilter::Group);
    let rows = services
        .pool()
        .transaction(None, async |txn| {
            rule_store::list_live(txn, None, None, filter).await
        })
        .await
        .map_err(|_| internal_error())?;
    let mut rules = Vec::with_capacity(rows.len());
    for row in rows {
        let body = row.stored_object().map_err(|_| internal_error())?;
        let sources = row
            .sources
            .as_deref()
            .map(serde_json::from_str::<Value>)
            .transpose()
            .map_err(|_| internal_error())?;
        rules.push(json!({
            "name": row.name,
            "description": row.description,
            "priority": row.priority,
            "enabled": row.enabled,
            "tags": row.tags,
            "sources": sources,
            "project_id": row.project_id,
            "body": body,
        }));
    }
    Ok(json_response(
        Status::OK,
        &json!({"view": "export", "rules": rules}),
    ))
}

async fn audit(services: &RuleServices, query: &Query) -> Reply {
    let session = query
        .last("session_id")
        .filter(|value| !value.is_empty())
        .map(uuid::Uuid::parse_str)
        .transpose()
        .map_err(|_| detail(Status::BAD_REQUEST, "Invalid session ID"))?;
    let limit = query
        .last("limit")
        .unwrap_or("50")
        .parse::<i64>()
        .ok()
        .filter(|value| *value >= 0)
        .ok_or_else(|| detail(Status::BAD_REQUEST, "Limit must be a nonnegative integer"))?;
    let entries = services
        .pool()
        .transaction(None, async |txn| {
            rule_store::audit_entries(txn, session, limit).await
        })
        .await
        .map_err(|_| internal_error())?;
    Ok(json_response(Status::OK, &json!({"entries": entries})))
}

async fn import(services: &RuleServices, parts: &Parts, body: Body) -> Reply {
    let request = json_body(&parts.headers, body).await?;
    let yaml = request["yaml"]
        .as_str()
        .ok_or_else(|| detail(Status::BAD_REQUEST, "Missing rule YAML"))?;
    let path = request["path"]
        .as_str()
        .map(FilePath::new)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| detail(Status::BAD_REQUEST, "Invalid rule file path"))?;
    let project = optional_import_id(&request, "project_id")?;
    let machine = optional_import_id(&request, "machine_id")?;
    let (project, root) = services
        .pool()
        .transaction(None, async |txn| {
            rule_store::import_checkout(txn, project, machine).await
        })
        .await
        .map_err(|_| internal_error())?;
    let canonical = matches!(
        path.extension().and_then(|value| value.to_str()),
        Some("yaml" | "yml")
    ) && root.as_deref().is_some_and(|root| {
        path.parent() == Some(FilePath::new(root).join(".gobby/workflows/rules").as_path())
    });
    let document: Value =
        serde_yaml::from_str(yaml).map_err(|_| detail(Status::BAD_REQUEST, "Invalid rule YAML"))?;
    let project = project.map(|id| id.to_string());
    let report = gobby_templates::landed_import::import_operator_rules(
        services.pool(),
        project.as_deref(),
        canonical,
        &document,
        crate::condition::regex_specs::cap_patterns,
        |name, definition| {
            Box::pin(async move {
                crate::rule_validation::validate_rule(definition, name, &Default::default())
                    .await
                    .valid()
            })
        },
    )
    .await
    .map_err(|error| {
        detail(
            gobby_core::domain_error::http::status(error.class()),
            error.message(),
        )
    })?;
    Ok(json_response(
        Status::OK,
        &json!({
            "synced": report.synced, "updated": report.updated,
            "errors": report.errors, "project_id": project,
        }),
    ))
}

fn optional_import_id(request: &Value, field: &str) -> Result<Option<uuid::Uuid>, Refused> {
    let value = &request[field];
    if value.is_null() {
        return Ok(None);
    }
    value
        .as_str()
        .and_then(|id| uuid::Uuid::parse_str(id).ok())
        .map(Some)
        .ok_or_else(|| detail(Status::BAD_REQUEST, format!("Invalid {field}")))
}

fn variable_writer(parts: &Parts) -> Result<(), Refused> {
    let refusal = match admission::of(parts) {
        Admission::Admitted(
            Caller::ApiKey { .. } | Caller::BreakGlass | Caller::Browser { .. },
        ) => {
            return Ok(());
        }
        Admission::Admitted(Caller::BrowserConfined(_)) => {
            Refusal::new(Status::FORBIDDEN, Some("browser_authority_refused"))
        }
        _ => Refusal::new(Status::UNAUTHORIZED, Some("route_not_permitted")),
    };
    Err(Box::new(refusal.into_response()))
}

fn variable_failure(failure: variables::Failure, selector: &str) -> Refused {
    if matches!(failure, variables::Failure::MissingName) {
        return unprocessable(&["body", "name"], "missing", "Field required");
    }
    let (status, message) = failure.detail(selector);
    detail(
        Status::from_u16(status).unwrap_or(Status::INTERNAL_SERVER_ERROR),
        message,
    )
}

async fn create_variable(services: &RuleServices, parts: &Parts, body: Body) -> Reply {
    variable_writer(parts)?;
    let body = definition_json_body(&parts.headers, body, "variable").await?;
    let row = variables::create(services.pool(), body)
        .await
        .map_err(|failure| variable_failure(failure, ""))?;
    Ok(json_response(
        Status::OK,
        &variables::definition_reply(&row),
    ))
}

async fn write_variable(
    services: &RuleServices,
    parts: &mut Parts,
    mutation: VariableMutation,
    body: Body,
) -> Reply {
    variable_writer(parts)?;
    let Path(selector) = parts
        .extract::<Path<String>>()
        .await
        .map_err(|_| detail(Status::BAD_REQUEST, "Invalid variable reference"))?;
    let pool = services.pool();
    let result = match mutation {
        VariableMutation::Update => {
            let body = definition_json_body(&parts.headers, body, "variable").await?;
            variables::update(pool, &selector, body).await
        }
        VariableMutation::Toggle => variables::toggle(pool, &selector).await,
        VariableMutation::Restore => {
            variables::restore(pool, &selector, embedded_variable_template).await
        }
        VariableMutation::Delete => {
            variables::delete(pool, &selector)
                .await
                .map_err(|failure| variable_failure(failure, &selector))?;
            return Ok(json_response(
                Status::OK,
                &json!({"status": "success", "deleted": true}),
            ));
        }
    };
    let row = result.map_err(|failure| variable_failure(failure, &selector))?;
    Ok(json_response(
        Status::OK,
        &variables::definition_reply(&row),
    ))
}

async fn get(services: &RuleServices, parts: &Parts, name: &str, project: Option<&str>) -> Reply {
    let found = admission::scoped_get(parts, || async {
        let row = services.rule_by_name(name, project).await?;
        // A miss has no project to disclose and uses Python's rule-specific error.
        let scope = row.as_ref().and_then(|row| row.project_id.clone());
        Ok::<_, rule_store::ReadError>(Some((row, scope)))
    })
    .await
    .map_err(lookup_refusal)?;
    let row = found
        .into_inner()
        .ok_or_else(|| detail(Status::NOT_FOUND, format!("Rule '{name}' not found")))?;
    let body = row.body().map_err(|_| {
        detail(
            Status::NOT_FOUND,
            format!("Rule '{name}' has an invalid stored definition"),
        )
    })?;
    let warnings = validation::stored_warnings(&row.name, &body).await;
    success(
        Status::OK,
        Map::from_iter([("rule".into(), views::detail(&row, &body, warnings))]),
    )
}

async fn json_body(headers: &HeaderMap, body: Body) -> Result<Value, Refused> {
    definition_json_body(headers, body, "rule").await
}

async fn definition_json_body(
    headers: &HeaderMap,
    body: Body,
    kind: &str,
) -> Result<Value, Refused> {
    const BODY_LIMIT: usize = crate::templates::DEFINITION_BODY_LIMIT;

    if !headers
        .get(CONTENT_TYPE)
        .is_some_and(|value| json_media_type(value.as_bytes()))
    {
        return Err(detail(
            Status::UNSUPPORTED_MEDIA_TYPE,
            "Expected a JSON body",
        ));
    }
    let bytes = to_bytes(body, BODY_LIMIT).await.map_err(|_| {
        detail(
            Status::BAD_REQUEST,
            format!("Unable to read {kind} definition body"),
        )
    })?;
    serde_json::from_slice(&bytes).map_err(|_| {
        detail(
            Status::BAD_REQUEST,
            format!("Invalid {kind} definition JSON"),
        )
    })
}

pub(super) fn admit_regexes(definition: &Value) -> Result<(), String> {
    admit_definition_regexes(definition, &parse_expression, &mut NativeCompiler)
        .map_err(regex_refusal)?;

    if let Some(effects) = definition.get("effects").and_then(Value::as_array) {
        let templates = Templates::new();
        let context = Map::new();
        for (index, effect) in effects.iter().enumerate() {
            let Some(reason) = effect.get("reason").and_then(Value::as_str) else {
                continue;
            };
            if !reason.contains("regex_search") && !reason.contains("regex_replace") {
                continue;
            }
            if let Err(ValidationRenderError::Pattern(error)) =
                templates.render_for_validation(reason, &context)
            {
                return Err(format!("effects.{index}.reason: {error}"));
            }
        }
    }
    Ok(())
}

async fn create(
    context: &FamilyContext,
    services: &RuleServices,
    headers: &HeaderMap,
    body: Body,
) -> Reply {
    let body = json_body(headers, body).await?;
    let definition = body
        .get("definition")
        .filter(|definition| definition.is_object())
        .ok_or_else(|| detail(Status::BAD_REQUEST, "Expected a rule definition object"))?;
    admit_regexes(definition).map_err(|message| detail(Status::BAD_REQUEST, message))?;

    let Some(name) = body.get("name").and_then(Value::as_str) else {
        return Err(unprocessable(
            &["body", "name"],
            "missing",
            "Field required",
        ));
    };
    let (row, body, warnings) = create_row(services, name, definition).await?;
    publish_created(context, &row.id);
    let rule = views::detail(
        &row,
        body.as_object().expect("prepared rule body is an object"),
        warnings,
    );
    success(Status::CREATED, Map::from_iter([("rule".into(), rule)]))
}

pub(super) async fn create_row(
    services: &RuleServices,
    name: &str,
    definition: &Value,
) -> Result<(RuleRow, Value, Vec<Value>), Refused> {
    let parsed = RuleDefinitionBody::parse(definition)
        .map_err(|error| detail(Status::BAD_REQUEST, format!("Validation failed: {error}")))?;
    validation::check_attestation_applicability(&parsed)
        .map_err(|message| detail(Status::BAD_REQUEST, message))?;
    let definition = prepare_rule_definition_for_persist(
        name,
        definition.as_object().cloned().unwrap_or_default(),
    )
    .map_err(|message| detail(Status::BAD_REQUEST, message))?;
    if let Some(variable) = validation::reserved_writer(&definition) {
        return Err(detail(
            Status::BAD_REQUEST,
            format!("Rule effects cannot write reserved workflow variable '{variable}'"),
        ));
    }
    let body = Value::Object(definition);
    let dry = validation::dry_run(name, &body).await;
    if !dry.errors.is_empty() {
        return Err(detail(
            Status::BAD_REQUEST,
            format!("Rule '{name}': {}", dry.errors.join("; ")),
        ));
    }
    let row = services
        .pool()
        .transaction(None, async |txn| {
            if let Some(existing) = rule_store::by_name(txn, name, None).await? {
                if existing.tag_names().any(|tag| tag == "gobby") {
                    return Err(CreateFailure::Bundled);
                }
                return Err(CreateFailure::Conflict);
            }
            validation::check_cap(txn, name, &body, None).await?;
            Ok(rule_store::insert_custom(txn, name, &body).await?)
        })
        .await
        .map_err(|failure: CreateFailure| failure.refusal(name))?;
    Ok((row, body, dry.warnings))
}

enum CreateFailure {
    Bundled,
    Conflict,
    Cap(String),
    Store,
}

impl From<TransactionError> for CreateFailure {
    fn from(error: TransactionError) -> Self {
        if matches!(error, TransactionError::Server(error) if error.code().map(|code| code.code()) == Some("23505"))
        {
            Self::Conflict
        } else {
            Self::Store
        }
    }
}

impl From<rule_store::ReadError> for CreateFailure {
    fn from(error: rule_store::ReadError) -> Self {
        match error {
            rule_store::ReadError::Database(error) => error.into(),
            _ => Self::Store,
        }
    }
}

impl From<validation::CapFailure> for CreateFailure {
    fn from(error: validation::CapFailure) -> Self {
        match error {
            validation::CapFailure::Refused(message) => Self::Cap(message),
            validation::CapFailure::Store(error) => error.into(),
        }
    }
}

impl CreateFailure {
    fn refusal(self, name: &str) -> Refused {
        match self {
            Self::Bundled => detail(
                Status::BAD_REQUEST,
                format!(
                    "Rule '{name}' conflicts with a bundled gobby template. Choose a different name."
                ),
            ),
            Self::Conflict => detail(Status::CONFLICT, format!("Rule '{name}' already exists")),
            Self::Cap(message) => detail(Status::BAD_REQUEST, message),
            Self::Store => internal_error(),
        }
    }
}

fn publish_created(context: &FamilyContext, id: &str) {
    let now = time::OffsetDateTime::now_utc();
    let micros = now.microsecond();
    let fraction = if micros == 0 {
        String::new()
    } else {
        format!(".{micros:06}")
    };
    let timestamp = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{fraction}+00:00",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second()
    );
    let frame = json!({"type": "workflow_event", "event": "rule_created", "definition_id": id, "timestamp": timestamp});
    let _ = context
        .publisher()
        .publish_frames(&frame, vec![frame.to_string()]);
}

fn regex_refusal(error: RegexAdmissionError) -> String {
    let reason = match error.refusal {
        RegexRefusal::Parse(ParseCause::Syntax) | RegexRefusal::Tokenization
            if error.field.starts_with("match.") =>
        {
            "invalid syntax in source that could not be proven inert"
        }
        RegexRefusal::Parse(ParseCause::Syntax) => "invalid syntax",
        RegexRefusal::Parse(ParseCause::Unsupported) => "unsupported Python syntax",
        RegexRefusal::Parse(ParseCause::Opaque) => "parser failure",
        RegexRefusal::Parse(ParseCause::Depth) => "expression exceeds parser depth limit",
        RegexRefusal::Parse(ParseCause::Resource) => "parser allocation failed",
        RegexRefusal::Tokenization => "invalid syntax (tokenization failed)",
        RegexRefusal::Surrogate => "unsupported lone surrogate",
        RegexRefusal::Template(_) => "invalid template",
        RegexRefusal::VerboseFlag => "unsupported regex verbose flag",
        RegexRefusal::Matcher => "pattern is incompatible with both regex engines",
    };
    if let Some((index, path)) = error
        .field
        .strip_prefix("effects[")
        .and_then(|rest| rest.split_once("]."))
    {
        return format!("effects.{index}.{path}: {reason}");
    }
    format!("{}: {reason}", error.field)
}

/// A request's query parameters; a repeated one reads as its last value.
struct Query(Vec<(String, String)>);

impl Query {
    fn of(parts: &Parts) -> Self {
        Self(parts.uri.query().map(query_pairs).unwrap_or_default())
    }

    fn last(&self, key: &str) -> Option<&str> {
        self.0
            .iter()
            .rev()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    }

    /// A Pydantic `bool | None` query parameter.
    fn flag(&self, key: &str) -> Result<Option<bool>, Refused> {
        let Some(value) = self.last(key) else {
            return Ok(None);
        };
        parse_flag(value).map(Some).ok_or_else(|| {
            unprocessable(
                &["query", key],
                "bool_parsing",
                "Input should be a valid boolean, unable to interpret input",
            )
        })
    }
}

pub(super) fn parse_flag(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "1" | "true" | "t" | "yes" | "y" | "on" => Some(true),
        "0" | "false" | "f" | "no" | "n" | "off" => Some(false),
        _ => None,
    }
}

fn row_project(row: RuleRow) -> (RuleRow, Option<String>) {
    let project = row.project_id.clone();
    (row, project)
}

#[derive(Clone, Copy)]
enum Facet {
    Groups,
    Tags,
}

/// `list_groups` and `list_tags`: distinct values over the readable live rows, sorted.
async fn facets(services: &RuleServices, parts: &Parts, facet: Facet) -> Reply {
    let rows = admission::scoped_list(parts, move |scope| async move {
        let project = match &scope {
            ListScope::Project(project) => Some(project.as_str()),
            ListScope::All => None,
        };
        let rows = services
            .pool()
            .transaction(None, async |txn| {
                rule_store::list_live(txn, project, None, None).await
            })
            .await?;
        Ok::<_, rule_store::ReadError>(rows.into_iter().map(row_project).collect())
    })
    .await
    .map_err(lookup_refusal)?;
    let mut values = BTreeSet::new();
    let mut numbers = Vec::new();
    for row in rows.iter().map(admission::Scoped::get) {
        let Ok(body) = row.body() else {
            continue;
        };
        match facet {
            Facet::Groups => {
                let Some(group) = body.get("group") else {
                    continue;
                };
                let group = PyValue::from_json(group).map_err(|_| internal_error())?;
                if !truthy(&group) {
                    continue;
                }
                match group {
                    PyValue::Str(group) => {
                        values.insert(group.to_string());
                    }
                    PyValue::Bool(_) | PyValue::Int(_) | PyValue::Float(_) => numbers.push(group),
                    _ => return Err(internal_error()),
                }
            }
            Facet::Tags => values.extend(row.tag_names().map(str::to_owned)),
        }
    }
    let key = match facet {
        Facet::Groups => "groups",
        Facet::Tags => "tags",
    };
    let values = if numbers.is_empty() {
        json!(values)
    } else {
        if !values.is_empty() {
            return Err(internal_error());
        }
        // Python sorts numeric groups together and deduplicates equal bools and numbers.
        numbers.sort_by(|left, right| {
            use std::cmp::Ordering::{Equal, Greater, Less};
            if compare(CmpOp::Lt, left, right).is_ok_and(|less| less) {
                Less
            } else if compare(CmpOp::Gt, left, right).is_ok_and(|greater| greater) {
                Greater
            } else {
                Equal
            }
        });
        numbers.dedup_by(|left, right| py_eq(left, right).is_ok_and(|equal| equal));
        Value::Array(numbers.iter().map(PyValue::to_json).collect())
    };
    success(Status::OK, Map::from_iter([(key.into(), values)]))
}

async fn list_variables(services: &RuleServices, parts: &Parts, query: &Query) -> Reply {
    let enabled = query.flag("enabled")?;
    let include_deleted = query.flag("include_deleted")?.unwrap_or(false);
    let selector = query.last("project_id");
    let rows = admission::scoped_list(parts, move |scope| async move {
        let project = match &scope {
            ListScope::Project(project) => Some(project.as_str()),
            ListScope::All => selector,
        };
        let rows = services
            .pool()
            .transaction(None, async |txn| {
                variable_store::list_definitions(txn, project, enabled, include_deleted).await
            })
            .await?;
        Ok::<_, variable_store::StoreError>(
            rows.into_iter()
                .map(|row| {
                    let project = row.variable.project_id.clone();
                    (row, project)
                })
                .collect(),
        )
    })
    .await
    .map_err(lookup_refusal)?;
    let body = variables::annotate_definitions(
        rows.iter().map(admission::Scoped::get),
        embedded_variable_template,
    )
    .map_err(|_| internal_error())?;
    Ok(json_response(Status::OK, &body))
}

/// `list_rules_endpoint`.
async fn list(
    context: &FamilyContext,
    services: &RuleServices,
    parts: &Parts,
    query: &Query,
) -> Reply {
    let enabled = query.flag("enabled")?;
    let filter = match (query.last("event"), query.last("group")) {
        (Some(event), _) if !event.is_empty() => Some(BodyFilter::Event(event)),
        (_, Some(group)) if !group.is_empty() => Some(BodyFilter::Group(group)),
        _ => None,
    };
    let selector = query.last("project_id");
    let rows = admission::scoped_list(parts, move |scope| async move {
        let project = match &scope {
            ListScope::Project(project) => Some(project.as_str()),
            ListScope::All => selector,
        };
        let rows = services
            .pool()
            .transaction(None, async |txn| {
                rule_store::list_live(txn, project, enabled, filter).await
            })
            .await?;
        Ok::<_, rule_store::ReadError>(rows.into_iter().map(row_project).collect())
    })
    .await
    .map_err(lookup_refusal)?;
    let rules: Vec<Value> = rows
        .iter()
        .map(admission::Scoped::get)
        .filter_map(|row| {
            let body = row.body().ok()?;
            Some(views::summary(row, &body, template_update(row)))
        })
        .collect();
    let config = context.config_epoch();
    let not_false = |key: &str| config.active_values.get(key) != Some(&Value::Bool(false));
    success(
        Status::OK,
        Map::from_iter([
            ("count".into(), json!(rules.len())),
            ("rules".into(), Value::Array(rules)),
            (
                "enforcement_enabled".into(),
                json!(not_false("rules.enforcement_enabled")),
            ),
            (
                "aggregate_blocks".into(),
                json!(not_false("rules.aggregate_blocks")),
            ),
        ]),
    )
}
