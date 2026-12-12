//! Native rule listings and their group and tag facets.

use std::collections::BTreeSet;

use axum::body::Body;
use axum::extract::Request;
use axum::http::header::CONTENT_TYPE;
use axum::http::request::Parts;
use axum::http::{HeaderValue, Method, Response, StatusCode as Status};
use gobby_core::admission::{self, Admission, ListScope, Refusal, query_pairs};
use gobby_core::family::FamilyContext;
use serde_json::{Map, Value, json};

use crate::condition::value::{CmpOp, Value as PyValue, compare, py_eq, truthy};

use super::rule_store::{self, BodyFilter, RuleRow};
use super::{RuleServices, RuleServicesBag, template_update, views};

/// The read-only routes this slice serves.
#[derive(Clone, Copy)]
pub(crate) enum Route {
    Groups,
    Tags,
    List,
}

impl Route {
    pub(crate) fn matches(method: &Method, path: &str) -> Option<Self> {
        if *method != Method::GET {
            return None;
        }
        match path {
            "/api/rules/groups" => Some(Self::Groups),
            "/api/rules/tags" => Some(Self::Tags),
            "/api/rules" => Some(Self::List),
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

/// One read-only rule request.
pub(crate) async fn serve(context: &FamilyContext, request: Request) -> Response<Body> {
    let (parts, _) = request.into_parts();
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
    };
    reply.unwrap_or_else(|response| *response)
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
