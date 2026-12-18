//! HTTP selection and translation for the dormant Skills family.

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, FromRequest, FromRequestParts, Path, Query, Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header::CONTENT_TYPE};
use axum::response::Response;
use axum::routing::{get, post};
use gobby_core::admission::{self, Admission, Caller, Refusal};
use gobby_core::domain_error::{DomainError, DomainErrorClass, http as errors};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::registry::Registry;
use crate::registry::http::{CreateSkill, ListSkills};
use crate::scanner::Scanner;

pub(crate) mod hubs;
pub(crate) mod install;
pub(crate) mod restore_defaults;

const ROOT: &str = "/api/skills";
const SEARCH: &str = "/api/skills/search";
const STATS: &str = "/api/skills/stats";
const SCAN: &str = "/api/skills/scan";
const ID: &str = "/api/skills/{skill_id}";
const TO_PROJECT: &str = "/api/skills/{skill_id}/move-to-project";
const TO_INSTALLED: &str = "/api/skills/{skill_id}/move-to-installed";
const RESTORE: &str = "/api/skills/{skill_id}/restore";
const EXPORT: &str = "/api/skills/{skill_id}/export";
const FILES: &str = "/api/skills/{skill_id}/files";
const FILE: &str = "/api/skills/{skill_id}/files/{*file_path}";
// Covers the scanner's 10 MiB content budget even at six JSON bytes per input byte.
const MAX_JSON_BODY_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone)]
pub(crate) struct HttpServices {
    pub(crate) registry: Arc<Registry>,
    pub(crate) scanner: Arc<Scanner>,
    pub(crate) default_project: Option<Uuid>,
}

pub(crate) fn claims(method: &Method, path: &str) -> bool {
    Route::of(method, path).is_some()
}

#[derive(Clone, Copy)]
enum Route {
    List,
    Search,
    Stats,
    Get(Uuid),
    Export(Uuid),
    ListFiles(Uuid),
    ReadFile,
    Create,
    Update(Uuid),
    Delete(Uuid),
    ToProject(Uuid),
    ToInstalled(Uuid),
    Restore(Uuid),
    WriteFile,
    Scan,
}

impl Route {
    fn of(method: &Method, path: &str) -> Option<Self> {
        match (method, path) {
            (&Method::GET, ROOT) => return Some(Self::List),
            (&Method::GET, SEARCH) => return Some(Self::Search),
            (&Method::GET, STATS) => return Some(Self::Stats),
            (&Method::POST, ROOT) => return Some(Self::Create),
            (&Method::POST, SCAN) => return Some(Self::Scan),
            _ => {}
        }
        let relative = path.strip_prefix("/api/skills/")?;
        let (id, tail) = match relative.split_once('/') {
            Some((id, tail)) => (id, Some(tail)),
            None => (relative, None),
        };
        let id = Uuid::parse_str(id).ok()?;
        match (method, tail) {
            (&Method::GET, None) => Some(Self::Get(id)),
            (&Method::GET, Some("export")) => Some(Self::Export(id)),
            (&Method::GET, Some("files")) => Some(Self::ListFiles(id)),
            (&Method::DELETE, None) => Some(Self::Delete(id)),
            (&Method::PUT, None) => Some(Self::Update(id)),
            (&Method::GET | &Method::PUT, Some(tail))
                if tail
                    .strip_prefix("files/")
                    .is_some_and(|file| !file.is_empty()) =>
            {
                Some(if method == Method::GET {
                    Self::ReadFile
                } else {
                    Self::WriteFile
                })
            }
            (&Method::POST, Some("move-to-project")) => Some(Self::ToProject(id)),
            (&Method::POST, Some("move-to-installed")) => Some(Self::ToInstalled(id)),
            (&Method::POST, Some("restore")) => Some(Self::Restore(id)),
            _ => None,
        }
    }
}

pub(crate) fn router<S: Clone + Send + Sync + 'static>(
    services: Option<HttpServices>,
) -> Router<S> {
    Router::new()
        .route(ROOT, get(serve).post(serve))
        .route(SEARCH, get(serve))
        .route(STATS, get(serve))
        .route(SCAN, post(serve))
        .route(ID, get(serve).delete(serve).put(serve))
        .route(TO_PROJECT, post(serve))
        .route(TO_INSTALLED, post(serve))
        .route(RESTORE, post(serve))
        .route(EXPORT, get(serve))
        .route(FILES, get(serve))
        .route(FILE, get(serve).put(serve))
        .with_state(services)
}

type Reply<T> = Result<T, (StatusCode, Value)>;

async fn serve(State(services): State<Option<HttpServices>>, request: Request) -> Response {
    let (mut parts, body) = request.into_parts();
    let Some(route) = Route::of(&parts.method, parts.uri.path()) else {
        return Refusal::not_found().into_response();
    };
    let confinement = match admission::of(&parts) {
        Admission::Admitted(Caller::BrowserConfined(scope)) => {
            match Uuid::parse_str(&scope.project_id) {
                Ok(project) => Some(project),
                Err(_) => {
                    return Refusal::new(StatusCode::FORBIDDEN, Some("browser_route_forbidden"))
                        .into_response();
                }
            }
        }
        Admission::Admitted(_) => None,
        Admission::Rejected(refusal) => return refusal.clone().into_response(),
        Admission::Unauthenticated => {
            return Refusal::new(StatusCode::UNAUTHORIZED, Some("missing_auth")).into_response();
        }
    };
    let Some(services) = services else {
        let (status, value) = errors::python::hub_unavailable();
        return json_response(status, value);
    };
    let file = if matches!(route, Route::ReadFile | Route::WriteFile) {
        match Path::<(Uuid, String)>::from_request_parts(&mut parts, &()).await {
            Ok(Path(file)) => Some(file),
            Err(_) => return Refusal::not_found().into_response(),
        }
    } else {
        None
    };
    let status = if matches!(route, Route::Create) {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    let result = match Query::<HashMap<String, String>>::try_from_uri(&parts.uri) {
        Ok(Query(query)) => dispatch(&services, route, confinement, &query, file, body).await,
        Err(_) => Err(detail(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid query parameters",
        )),
    };
    match result {
        Ok(value) => json_response(status, value),
        Err((status, value)) => json_response(status, value),
    }
}

async fn dispatch(
    services: &HttpServices,
    route: Route,
    confinement: Option<Uuid>,
    query: &HashMap<String, String>,
    file: Option<(Uuid, String)>,
    body: Body,
) -> Reply<Value> {
    let registry = &services.registry;
    match route {
        Route::List => {
            let list = ListSkills {
                project: read_project(query, confinement, services.default_project)?,
                enabled: query_bool(query, "enabled")?,
                category: query
                    .get("category")
                    .map(String::as_str)
                    .filter(|value| !value.is_empty()),
                include_deleted: query_bool(query, "include_deleted")?.unwrap_or(false),
                limit: query_int(query, "limit", 50)?,
                offset: query_int(query, "offset", 0)?,
            };
            let skills = registry.http_list(list).await.map_err(domain)?;
            Ok(json!({"skills": skills}))
        }
        Route::Stats => registry
            .http_stats(read_project(query, confinement, services.default_project)?)
            .await
            .map_err(domain),
        Route::Search => {
            let text = required_query(query, "q")?;
            let limit = query_int(query, "limit", 20)?;
            let project = read_project(query, confinement, None)?;
            let results = registry
                .http_search(text, project, limit)
                .await
                .map_err(domain)?;
            Ok(json!({"query": text, "count": results.len(), "results": results}))
        }
        Route::Get(id) => registry
            .http_get(id)
            .await
            .map_err(domain)?
            .ok_or_else(|| skill_missing(id)),
        Route::Export(id) => {
            let skill = registry
                .http_get(id)
                .await
                .map_err(domain)?
                .ok_or_else(|| skill_missing(id))?;
            export_skill(skill).map_err(domain)
        }
        Route::ListFiles(id) => registry
            .http_files(id, query.get("path_prefix").map(String::as_str))
            .await
            .map_err(domain)?
            .ok_or_else(|| skill_missing(id)),
        Route::ReadFile => {
            let Some((id, path)) = file else {
                return Err(detail(StatusCode::NOT_FOUND, "Not Found"));
            };
            registry
                .http_read_file(id, &path)
                .await
                .map_err(domain)?
                .ok_or_else(|| {
                    detail(
                        StatusCode::NOT_FOUND,
                        format!("Skill file not found: {path}"),
                    )
                })
        }
        Route::Create => {
            let request: CreateSkill = decode(body, &["name", "description", "content"]).await?;
            let project = request.project_id.or(services.default_project);
            registry.http_create(request, project).await.map_err(domain)
        }
        Route::Update(id) => {
            let update = decode(body, &[]).await?;
            registry.http_update(id, update).await.map_err(|err| {
                if err.class() == DomainErrorClass::Missing {
                    skill_missing(id)
                } else {
                    domain(err)
                }
            })
        }
        Route::Delete(id) => {
            let purged = registry.http_delete(id).await.map_err(|err| {
                if err.class() == DomainErrorClass::Missing {
                    detail(StatusCode::NOT_FOUND, "Skill not found")
                } else {
                    domain(err)
                }
            })?;
            Ok(json!({"deleted": true, "purged": purged, "id": id}))
        }
        Route::ToProject(id) => {
            let project = parse_project(required_query(query, "project_id")?)?;
            moved(registry, id, Some(project)).await
        }
        Route::ToInstalled(id) => moved(registry, id, None).await,
        Route::Restore(id) => {
            let skill = registry
                .http_restore(id)
                .await
                .map_err(|err| match err.class() {
                    DomainErrorClass::Conflict => detail(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "A live skill already occupies this name and scope.",
                    ),
                    DomainErrorClass::Missing => skill_missing(id),
                    _ => domain(err),
                })?;
            Ok(json!({"restored": true, "skill": skill}))
        }
        Route::WriteFile => {
            let Some((id, path)) = file else {
                return Err(detail(StatusCode::NOT_FOUND, "Not Found"));
            };
            let request: Content = decode(body, &["content"]).await?;
            let missing_file = || {
                detail(
                    StatusCode::NOT_FOUND,
                    format!("Skill file not found: {path}"),
                )
            };
            if path
                .split('/')
                .any(|part| part.is_empty() || matches!(part, "." | ".."))
                || path.contains(['\\', '\0'])
            {
                return Err(missing_file());
            }
            let value = registry
                .write_file(None, id, &path, &request.content)
                .await
                .map_err(domain)?
                .ok_or_else(missing_file)?;
            registry.http_updated(id);
            Ok(value)
        }
        Route::Scan => {
            let request: Content = decode(body, &["content"]).await?;
            let scanner = Arc::clone(&services.scanner);
            let result = tokio::task::spawn_blocking(move || scanner.scan(&request.content, &[]))
                .await
                .map_err(|err| domain(DomainError::internal(err)))?;
            let report = result.map_err(|err| {
                detail(
                    StatusCode::from_u16(err.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                    err.to_string(),
                )
            })?;
            serde_json::to_value(&*report).map_err(|err| domain(DomainError::internal(err)))
        }
    }
}

fn export_skill(mut skill: Value) -> Result<Value, DomainError> {
    skill["metadata"].sort_all_objects();
    let name = skill["name"]
        .as_str()
        .ok_or_else(|| DomainError::new(DomainErrorClass::Internal, "Stored skill has no name"))?;
    let content = skill["content"].as_str().ok_or_else(|| {
        DomainError::new(DomainErrorClass::Internal, "Stored skill has no content")
    })?;
    let mut frontmatter = BTreeMap::from([
        ("name", &skill["name"]),
        ("description", &skill["description"]),
    ]);
    for key in [
        "version",
        "license",
        "compatibility",
        "allowed_tools",
        "metadata",
    ] {
        let value = &skill[key];
        if value.as_str().is_some_and(|text| !text.is_empty())
            || value.as_array().is_some_and(|items| !items.is_empty())
            || value.as_object().is_some_and(|items| !items.is_empty())
        {
            frontmatter.insert(key, value);
        }
    }
    let yaml = crate::parser::export_frontmatter(&frontmatter).map_err(DomainError::internal)?;
    Ok(json!({
        "skill_id": skill["id"],
        "name": name,
        "filename": format!("{name}/SKILL.md"),
        "content": format!("---\n{}\n---\n\n{content}", yaml.trim_end()),
    }))
}

async fn moved(registry: &Registry, id: Uuid, project: Option<Uuid>) -> Reply<Value> {
    let skill = registry
        .http_move(id, project)
        .await
        .map_err(|err| match err.class() {
            DomainErrorClass::Missing => {
                detail(StatusCode::BAD_REQUEST, format!("Skill {id} not found"))
            }
            DomainErrorClass::Validation => detail(StatusCode::BAD_REQUEST, err.message()),
            _ => domain(err),
        })?;
    Ok(json!({"moved": true, "skill": skill}))
}

#[derive(serde::Deserialize)]
struct Content {
    content: String,
}

async fn decode<T: DeserializeOwned>(body: Body, required: &[&str]) -> Reply<T> {
    let mut request = Request::new(body);
    DefaultBodyLimit::max(MAX_JSON_BODY_BYTES).apply(&mut request);
    let bytes = Bytes::from_request(request, &()).await.map_err(|err| {
        if err.status() == StatusCode::PAYLOAD_TOO_LARGE {
            detail(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Skill request body is too large",
            )
        } else {
            detail(StatusCode::BAD_REQUEST, "Could not read skill request body")
        }
    })?;
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| {
        detail(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid JSON request body",
        )
    })?;
    let missing: Vec<_> = required.iter().filter(|name| value.get(**name).is_none())
        .map(|name| json!({"type": "missing", "loc": ["body", name], "msg": "Field required", "input": value}))
        .collect();
    if !missing.is_empty() {
        return Err((StatusCode::UNPROCESSABLE_ENTITY, json!({"detail": missing})));
    }
    serde_json::from_value(value).map_err(|_| {
        detail(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid skill request body",
        )
    })
}

fn read_project(
    query: &HashMap<String, String>,
    confinement: Option<Uuid>,
    fallback: Option<Uuid>,
) -> Reply<Option<Uuid>> {
    if confinement.is_some() {
        return Ok(confinement);
    }
    query
        .get("project_id")
        .filter(|project| !project.is_empty())
        .map(|raw| parse_project(raw))
        .transpose()
        .map(|project| project.or(fallback))
}

fn parse_project(raw: &str) -> Reply<Uuid> {
    Uuid::parse_str(raw)
        .map_err(|_| detail(StatusCode::INTERNAL_SERVER_ERROR, "Invalid project ID"))
}

fn required_query<'a>(query: &'a HashMap<String, String>, name: &str) -> Reply<&'a str> {
    query
        .get(name)
        .map(String::as_str)
        .ok_or_else(|| query_error(name, "missing", "Field required", None))
}

fn query_int(query: &HashMap<String, String>, name: &str, default: i64) -> Reply<i64> {
    query.get(name).map_or(Ok(default), |raw| {
        raw.parse().map_err(|_| {
            query_error(
                name,
                "int_parsing",
                "Input should be a valid integer, unable to parse string as an integer",
                Some(raw),
            )
        })
    })
}

fn query_bool(query: &HashMap<String, String>, name: &str) -> Reply<Option<bool>> {
    query
        .get(name)
        .map(|raw| match raw.to_ascii_lowercase().as_str() {
            "1" | "true" | "on" | "yes" | "t" | "y" => Ok(true),
            "0" | "false" | "off" | "no" | "f" | "n" => Ok(false),
            _ => Err(query_error(
                name,
                "bool_parsing",
                "Input should be a valid boolean, unable to interpret input",
                Some(raw),
            )),
        })
        .transpose()
}

fn query_error(name: &str, kind: &str, message: &str, input: Option<&str>) -> (StatusCode, Value) {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({"detail": [{"type": kind, "loc": ["query", name], "msg": message, "input": input}]}),
    )
}

fn skill_missing(id: Uuid) -> (StatusCode, Value) {
    detail(StatusCode::NOT_FOUND, format!("Skill {id} not found"))
}

fn domain(error: DomainError) -> (StatusCode, Value) {
    if error.class() == DomainErrorClass::Validation {
        detail(StatusCode::UNPROCESSABLE_ENTITY, error.message())
    } else {
        errors::parts(&error)
    }
}

/// The refusal for any caller other than an unconfined operator, or `None` to proceed.
fn refuse_unless_operator(parts: &axum::http::request::Parts) -> Option<Response> {
    let refusal = match admission::of(parts) {
        Admission::Admitted(
            Caller::ApiKey { .. } | Caller::Browser { .. } | Caller::BreakGlass,
        ) => return None,
        Admission::Admitted(Caller::BrowserConfined(_)) => {
            Refusal::new(StatusCode::FORBIDDEN, Some("browser_route_forbidden"))
        }
        Admission::Admitted(_) => Refusal::new(StatusCode::FORBIDDEN, None),
        Admission::Rejected(refusal) => refusal.clone(),
        Admission::Unauthenticated => Refusal::new(StatusCode::UNAUTHORIZED, Some("missing_auth")),
    };
    Some(refusal.into_response())
}

fn detail(status: StatusCode, message: impl Into<String>) -> (StatusCode, Value) {
    (status, json!({"detail": message.into()}))
}

fn json_response(status: StatusCode, value: Value) -> Response {
    let mut response = Response::new(Body::from(value.to_string()));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}
