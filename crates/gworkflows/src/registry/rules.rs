//! Native rule reads and authored-rule refusal checks.

use std::collections::BTreeSet;

use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::header::CONTENT_TYPE;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, Response, StatusCode as Status};
use gobby_core::admission::{self, Admission, ListScope, Refusal, json_media_type, query_pairs};
use gobby_core::family::FamilyContext;
use serde_json::{Map, Value, json};

use crate::condition::ParseCause;
use crate::condition::regex_specs::{
    NativeCompiler, RegexAdmissionError, RegexRefusal, admit_definition_regexes,
};
use crate::condition::value::{CmpOp, Value as PyValue, compare, py_eq, truthy};
use crate::normalize::python_source::parse_expression;
use crate::templates::{Templates, ValidationRenderError};

use super::rule_store::{self, BodyFilter, RuleRow};
use super::{RuleServices, RuleServicesBag, template_update, views};

/// The routes this slice serves.
#[derive(Clone, Copy)]
pub(crate) enum Route {
    Groups,
    Tags,
    List,
    CheckCreate,
}

impl Route {
    pub(crate) fn matches(method: &Method, path: &str) -> Option<Self> {
        match (method, path) {
            (&Method::GET, "/api/rules/groups") => Some(Self::Groups),
            (&Method::GET, "/api/rules/tags") => Some(Self::Tags),
            (&Method::GET, "/api/rules") => Some(Self::List),
            (&Method::POST, "/api/rules") => Some(Self::CheckCreate),
            _ => None,
        }
    }
}

/// A refusal answer, boxed so every route `Result` stays small.
type Refused = Box<Response<Body>>;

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
    let (parts, body) = request.into_parts();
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
        Route::List => list(context, &services.0, &parts, &Query::of(&parts)).await,
        Route::CheckCreate => check_create(&parts.headers, body).await,
    };
    reply.unwrap_or_else(|response| *response)
}

async fn check_create(headers: &HeaderMap, body: Body) -> Reply {
    const BODY_LIMIT: usize = 2 * 1024 * 1024;

    if !headers
        .get(CONTENT_TYPE)
        .is_some_and(|value| json_media_type(value.as_bytes()))
    {
        return Err(detail(
            Status::UNSUPPORTED_MEDIA_TYPE,
            "Expected a JSON body",
        ));
    }
    let bytes = to_bytes(body, BODY_LIMIT)
        .await
        .map_err(|_| detail(Status::BAD_REQUEST, "Unable to read rule definition body"))?;
    let body: Value = serde_json::from_slice(&bytes)
        .map_err(|_| detail(Status::BAD_REQUEST, "Invalid rule definition JSON"))?;
    let definition = body
        .get("definition")
        .filter(|definition| definition.is_object())
        .ok_or_else(|| detail(Status::BAD_REQUEST, "Expected a rule definition object"))?;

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
                return Err(detail(
                    Status::BAD_REQUEST,
                    format!("effects.{index}.reason: {error}"),
                ));
            }
        }
    }

    Err(detail(
        Status::NOT_IMPLEMENTED,
        "Native rule creation is not implemented",
    ))
}

fn regex_refusal(error: RegexAdmissionError) -> Refused {
    let reason = match error.refusal {
        RegexRefusal::Parse(ParseCause::Syntax) => "invalid syntax",
        RegexRefusal::Parse(ParseCause::Unsupported) => "unsupported Python syntax",
        RegexRefusal::Parse(ParseCause::Opaque) => "parser failure",
        RegexRefusal::Parse(ParseCause::Depth) => "expression exceeds parser depth limit",
        RegexRefusal::Parse(ParseCause::Resource) => "parser allocation failed",
        RegexRefusal::Tokenization => "invalid expression tokens",
        RegexRefusal::Surrogate => "unsupported lone surrogate",
        RegexRefusal::Template(_) => "invalid template",
        RegexRefusal::VerboseFlag => "unsupported regex verbose flag",
        RegexRefusal::Matcher => "pattern is incompatible with both regex engines",
    };
    detail(Status::BAD_REQUEST, format!("{}: {reason}", error.field))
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
        match value.to_ascii_lowercase().as_str() {
            "1" | "true" | "t" | "yes" | "y" | "on" => Ok(Some(true)),
            "0" | "false" | "f" | "no" | "n" | "off" => Ok(Some(false)),
            _ => Err(unprocessable(
                &["query", key],
                "bool_parsing",
                "Input should be a valid boolean, unable to interpret input",
            )),
        }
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
