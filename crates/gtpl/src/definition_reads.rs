//! The agent-definition read routes: list (`agents.py:181-213`), export (`:215-254`) and get
//! by name (`:256-279`), with Python's item projection `_row_to_api_dict` (`:146-179`).
//!
//! A row whose body fails validation is left out of a list and reads as a `null` definition
//! by name; its export fails with Python's catch-all 500. Each item's `has_template_update`
//! compares the row with the bundled template of its name (approved ruling 1, coordinator
//! message `127311b5`): Python keys a template by its declared name, reads only the agent
//! directory's own `*.yaml` files and leaves out a template that fails validation
//! (`workflows/template_hashes.py:143-166,224-247`), and a row drifts when its normalized
//! body differs from the template's, `enabled` aside.

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_TYPE};
use axum::http::{HeaderValue, Response, StatusCode};
use gobby_assets::AssetTree;
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};
use url::form_urlencoded;
use uuid::Uuid;

use crate::agent_model::{AgentDefinitionBody, AgentRowMetadata, InputMode};
use crate::definition_store::{self, StoredRow};
use crate::sync::rule_store::RegexExtractor;
use crate::yaml;

/// The directory of the bundled agent templates.
pub(crate) const AGENT_TEMPLATES: &str = "workflows/agents";

/// Python's catch-all answer (`agents.py:211-213,252-254,277-279`).
const INTERNAL: &str = "Internal server error";

/// What the routes need: the serve pool, the bundled templates an import copies, the reader of
/// the regexes a string carries, and those templates by declared name, read once.
#[derive(Clone)]
pub(crate) struct Services {
    pub(crate) pool: Arc<Pool>,
    pub(crate) assets: &'static AssetTree,
    pub(crate) extract: RegexExtractor,
    templates: Arc<Templates>,
}

impl Services {
    pub(crate) fn new(
        pool: Arc<Pool>,
        assets: &'static AssetTree,
        extract: RegexExtractor,
    ) -> Self {
        Self {
            pool,
            assets,
            extract,
            templates: Arc::new(Templates::load(assets)),
        }
    }
}

/// The bundled agent templates by declared name, each as its normalized body without
/// `enabled`.
struct Templates(HashMap<String, Value>);

impl Templates {
    /// Python's `_load_agents`: the directory's own `*.yaml` files in path order, a later
    /// file of one name replacing an earlier one, and a file that is not a valid definition
    /// left out.
    fn load(assets: &AssetTree) -> Self {
        let mut files: Vec<(&str, &str, &[u8])> = assets
            .under(AGENT_TEMPLATES)
            .filter_map(|(path, bytes)| {
                let file = path.strip_prefix(AGENT_TEMPLATES)?.strip_prefix('/')?;
                let stem = file.strip_suffix(".yaml")?;
                (!file.contains('/') && !file.starts_with('.')).then_some((path, stem, bytes))
            })
            .collect();
        files.sort_by_key(|&(path, _, _)| path);
        let mut templates = HashMap::new();
        for (_, stem, bytes) in files {
            let Ok(text) = std::str::from_utf8(bytes) else {
                continue;
            };
            let Ok(Value::Object(mut data)) = yaml::decode(text) else {
                continue;
            };
            data.entry("name")
                .or_insert_with(|| Value::String(stem.to_owned()));
            let Ok(body) =
                AgentDefinitionBody::validate(Value::Object(data), InputMode::IgnoreExtras)
            else {
                continue;
            };
            if let Some(name) = body.normalized()["name"].as_str() {
                templates.insert(name.to_owned(), without_enabled(body.normalized()));
            }
        }
        Self(templates)
    }

    /// Python's `has_drift`: false with no template of `name`, else whether the normalized
    /// body differs from the template's.
    fn drift(&self, name: &str, normalized: &Value) -> bool {
        self.0
            .get(name)
            .is_some_and(|template| *template != without_enabled(normalized))
    }
}

/// A normalized body without `enabled`, which the row's toggle owns.
fn without_enabled(normalized: &Value) -> Value {
    let mut body = normalized.clone();
    if let Some(fields) = body.as_object_mut() {
        fields.shift_remove("enabled");
    }
    body
}

/// A read route and the definition name it names.
pub(crate) enum Read<'a> {
    List,
    Get(&'a str),
    Export(&'a str),
}

/// The answer to an operator's read. The query is read only now, after the gate (approved
/// ruling 2, coordinator message `127311b5`).
pub(crate) async fn serve(
    services: &Services,
    read: Read<'_>,
    query: Option<&str>,
) -> Response<Body> {
    let query = parameters(query);
    let project_id = query.get("project_id").map(String::as_str);
    let answer = match read {
        Read::List => list(services, &query, project_id).await,
        Read::Get(name) => get(services, name, project_id).await,
        Read::Export(name) => export(services, name, project_id).await,
    };
    answer.unwrap_or_else(|refusal| *refusal)
}

/// The query's parameters; FastAPI reads a repeated scalar parameter's last value.
pub(crate) fn parameters(query: Option<&str>) -> HashMap<String, String> {
    query
        .map(|query| {
            form_urlencoded::parse(query.as_bytes())
                .into_owned()
                .collect()
        })
        .unwrap_or_default()
}

/// A read's early answer, boxed so each `Result` stays small; `?` boxes a bare response.
type Refusal = Box<Response<Body>>;

type Answer = Result<Response<Body>, Refusal>;

async fn list(
    services: &Services,
    query: &HashMap<String, String>,
    project_id: Option<&str>,
) -> Answer {
    let include_deleted = match query.get("include_deleted") {
        None => false,
        Some(raw) => bool_word(raw).ok_or_else(|| bool_parsing("include_deleted", raw))?,
    };
    let resolved = query.get("resolved").is_some_and(|raw| raw == "true");
    let rows = if resolved {
        let project = project_id
            .map(Uuid::parse_str)
            .transpose()
            .map_err(|_| internal())?;
        services
            .pool
            .read_snapshot(async |tx| definition_store::resolved(tx, None, project).await)
            .await
    } else {
        definition_store::list_all(&services.pool, project_id, include_deleted).await
    }
    .map_err(|_| internal())?;
    let enabled = match query.get("enabled").filter(|_| resolved) {
        None => None,
        Some(raw) => Some(bool_word(raw).ok_or_else(|| bool_parsing("enabled", raw))?),
    };
    let source = query
        .get("source_filter")
        .filter(|filter| !filter.is_empty());
    let surface = query
        .get("surface_filter")
        .filter(|filter| !filter.is_empty());
    let mut invalid = Vec::new();
    let items: Vec<Value> = rows
        .iter()
        .filter(|row| enabled.is_none_or(|enabled| row.enabled == enabled))
        .filter_map(|row| {
            let mut definition = item(row, &services.templates);
            if resolved && let Some(definition) = &mut definition {
                definition["project_id"] = json!(row.project_id);
                if let Some(description) =
                    row.description.as_deref().filter(|value| !value.is_empty())
                {
                    definition["definition"]["description"] = json!(description);
                }
                if let Some(body) = definition["definition"].as_object_mut() {
                    body.remove("api_token");
                }
            }
            if resolved && definition.is_none() {
                invalid.push(row.name.as_str());
            }
            definition
        })
        .filter(|item| source.is_none_or(|source| holds(&item["sources"], source)))
        .filter(|item| {
            surface.is_none_or(|surface| match item["definition"].get("surfaces") {
                Some(surfaces) => holds(surfaces, surface),
                None => surface == "spawn",
            })
        })
        .collect();
    let count = items.len();
    let mut body = json!({"status": "success", "definitions": items, "count": count});
    if resolved {
        body["invalid_definitions"] = json!(invalid);
    }
    Ok(json_answer(StatusCode::OK, &body))
}

async fn get(services: &Services, name: &str, project_id: Option<&str>) -> Answer {
    let row = found(services, name, project_id).await?;
    let definition = item(&row, &services.templates);
    let mut response = json_answer(
        StatusCode::OK,
        &json!({"status": "success", "definition": definition}),
    );
    if let Some(project) = row.project_id.as_deref()
        && let Ok(project) = HeaderValue::from_str(project)
    {
        response
            .headers_mut()
            .insert("x-gobby-definition-project-id", project);
    }
    Ok(response)
}

async fn export(services: &Services, name: &str, project_id: Option<&str>) -> Answer {
    let row = found(services, name, project_id).await?;
    let body = AgentDefinitionBody::validate(Value::Object(row.body), InputMode::IgnoreExtras)
        .map_err(|_| internal())?;
    let yaml = body.export_yaml().map_err(|_| internal())?;
    // Starlette encodes a header as Latin-1, and a name it cannot encode fails the route.
    let disposition: Option<Vec<u8>> = format!("attachment; filename=\"{name}.yaml\"")
        .chars()
        .map(|c| u8::try_from(u32::from(c)).ok())
        .collect();
    let disposition = disposition
        .and_then(|bytes| HeaderValue::from_bytes(&bytes).ok())
        .ok_or_else(internal)?;
    let mut response = Response::new(Body::from(yaml));
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/x-yaml"));
    headers.insert(CONTENT_DISPOSITION, disposition);
    Ok(response)
}

/// The live row `name` reads as, or Python's 404.
async fn found(
    services: &Services,
    name: &str,
    project_id: Option<&str>,
) -> Result<StoredRow, Refusal> {
    definition_store::get_by_name(&services.pool, name, project_id)
        .await
        .map_err(|_| internal())?
        .ok_or_else(|| {
            Box::new(json_answer(
                StatusCode::NOT_FOUND,
                &json!({"detail": format!("Agent definition '{name}' not found")}),
            ))
        })
}

/// `_row_to_api_dict` (`agents.py:146-179`): the validated body's `exclude_none` projection
/// with `is_local`, then the row's metadata; `None` for a body that fails validation.
fn item(row: &StoredRow, templates: &Templates) -> Option<Value> {
    let body =
        AgentDefinitionBody::validate(Value::Object(row.body.clone()), InputMode::IgnoreExtras)
            .ok()?;
    let normalized = body.normalized();
    let mut definition = body.document_body();
    definition["is_local"] = Value::Bool(is_local(normalized));
    let sources: Option<Vec<String>> = normalized["sources"].as_array().map(|sources| {
        sources
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    });
    let metadata = AgentRowMetadata {
        source: &row.source,
        enabled: row.enabled,
        db_id: &row.id,
        deleted_at: row.deleted_at.as_deref(),
        tags: row.tags.as_deref(),
        sources: sources.as_deref(),
        has_template_update: templates.drift(&row.name, normalized),
    };
    let mut item = json!({ "definition": definition });
    if let (Some(fields), Value::Object(metadata)) = (item.as_object_mut(), metadata.document()) {
        fields.extend(metadata);
    }
    Some(item)
}

/// Python's `is_local_agent_definition`: a provider or model naming an endpoint.
fn is_local(normalized: &Value) -> bool {
    ["provider", "model"].iter().any(|field| {
        normalized[*field]
            .as_str()
            .is_some_and(|value| value.trim().to_lowercase().starts_with("endpoint:"))
    })
}

/// Python's `needle in values` on a list of strings.
fn holds(values: &Value, needle: &str) -> bool {
    values
        .as_array()
        .is_some_and(|values| values.iter().any(|value| value.as_str() == Some(needle)))
}

/// Pydantic's reading of a query word as a boolean.
fn bool_word(raw: &str) -> Option<bool> {
    match raw.to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" | "t" | "y" => Some(true),
        "0" | "false" | "off" | "no" | "f" | "n" => Some(false),
        _ => None,
    }
}

/// FastAPI's 422 for a query parameter that is not a boolean.
fn bool_parsing(field: &str, raw: &str) -> Response<Body> {
    json_answer(
        StatusCode::UNPROCESSABLE_ENTITY,
        &json!({"detail": [{
            "type": "bool_parsing",
            "loc": ["query", field],
            "msg": "Input should be a valid boolean, unable to interpret input",
            "input": raw,
        }]}),
    )
}

/// Python's catch-all 500.
pub(crate) fn internal() -> Response<Body> {
    json_answer(
        StatusCode::INTERNAL_SERVER_ERROR,
        &json!({"detail": INTERNAL}),
    )
}

/// `body` as a JSON answer with `status`.
pub(crate) fn json_answer(status: StatusCode, body: &Value) -> Response<Body> {
    let mut response = Response::new(Body::from(body.to_string()));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}
