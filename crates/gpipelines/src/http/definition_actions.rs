//! Additional pipeline definition actions and bundled template comparison.

use std::collections::HashMap;

use axum::body::Body;
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_TYPE};
use axum::http::request::Parts;
use axum::http::{HeaderValue, Request, Response, StatusCode};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::json::Json;
use gobby_core::pyyaml::{KeyOrder, safe_dump};
use gobby_runtime::pystr;
use gobby_templates::decode_definition_yaml_bounded;
use gobby_templates::rule_digest::compute_definition_hash;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    Error, Fields, PipelineDefinitions, definition, definition_id, definition_segments, dump_json,
    respond,
};
use crate::model::normalize;
use crate::store::{CreateDefinition, DefinitionPatch, DefinitionSource, PipelineDefinitionRow};

// Match the 2 MiB HTTP body limit for decoded YAML so aliases cannot raise
// the budget beyond what direct input gets.
const MAX_DECODED_YAML_BYTES: usize = 2 * 1024 * 1024;

pub(super) enum Action {
    Templates,
    Import,
    Export,
    Duplicate,
    MoveToProject,
    MoveToGlobal,
    RestoreTemplate,
}

#[derive(Default)]
pub(super) struct Templates(HashMap<String, Template>);

struct Template {
    body: Value,
    hash: String,
}

impl FromIterator<(String, Value)> for Templates {
    fn from_iter<I: IntoIterator<Item = (String, Value)>>(templates: I) -> Self {
        Self(
            templates
                .into_iter()
                .filter(|(_, body)| body.is_object())
                .filter_map(|(name, body)| {
                    let hash = compute_definition_hash(&body.to_string()).ok()?;
                    Some((name, Template { body, hash }))
                })
                .collect(),
        )
    }
}

impl Templates {
    pub(super) fn has_drift(&self, row: &PipelineDefinitionRow) -> bool {
        self.differing_template(row).is_some()
    }

    fn differing_template(&self, row: &PipelineDefinitionRow) -> Option<&Value> {
        let template = self.0.get(&row.name)?;
        let installed = compute_definition_hash(&row.definition_json.to_string()).ok()?;
        (installed != template.hash).then_some(&template.body)
    }
}

impl PipelineDefinitions {
    pub(super) async fn execute_action(
        &self,
        action: Action,
        parts: Parts,
        body: Body,
        confined: bool,
    ) -> Result<Response<Body>, Error> {
        let raw_id = definition_segments(parts.uri.path())
            .map(|(id, _)| id)
            .ok_or_else(|| Error::detail(StatusCode::NOT_FOUND, "Not Found"))?;
        let value = match action {
            Action::Templates => catalog(),
            Action::Import => {
                let fields = Fields::read(Request::from_parts(parts, body)).await?;
                let row = self
                    .store
                    .create(import_definition(&fields)?)
                    .await
                    .map_err(import_error)?;
                (self.observer)("pipeline_created", row.id);
                definition(row)
            }
            Action::Export => return export(self.get(&parts, raw_id, confined).await?),
            Action::Duplicate => {
                let raw_id = raw_id.to_owned();
                let fields = Fields::read(Request::from_parts(parts, body)).await?;
                let name = fields.required_text("new_name")?.to_owned();
                let row = self
                    .store
                    .duplicate(definition_id(&raw_id)?, name)
                    .await
                    .map_err(conflict_or_lookup)?;
                (self.observer)("pipeline_created", row.id);
                definition(row)
            }
            Action::MoveToProject => {
                let raw_id = raw_id.to_owned();
                let fields = Fields::read(Request::from_parts(parts, body)).await?;
                let project = fields.required_text("project_id")?;
                let id = definition_id(&raw_id)?;
                let project_id = Uuid::parse_str(project).map_err(|_| Error::internal())?;
                let row = self
                    .store
                    .move_to_project(id, project_id)
                    .await
                    .map_err(|error| Error::lookup(&error))?;
                (self.observer)("pipeline_updated", id);
                definition(row)
            }
            Action::MoveToGlobal => {
                let id = definition_id(raw_id)?;
                let row = self
                    .store
                    .move_to_global(id)
                    .await
                    .map_err(|error| Error::lookup(&error))?;
                (self.observer)("pipeline_updated", id);
                definition(row)
            }
            Action::RestoreTemplate => {
                let row = self.get(&parts, raw_id, confined).await?;
                self.restore_template(row).await?
            }
        };
        Ok(respond(StatusCode::OK, &value))
    }

    async fn restore_template(&self, row: PipelineDefinitionRow) -> Result<Value, Error> {
        let Some(body) = self.templates.differing_template(&row) else {
            return Ok(
                json!({"status": "success", "message": "Definition already matches template"}),
            );
        };
        let id = row.id;
        let row = self
            .store
            .update(
                id,
                DefinitionPatch {
                    definition_json: Some(body.clone()),
                    ..DefinitionPatch::default()
                },
            )
            .await
            .map_err(|error| Error::lookup(&error))?;
        (self.observer)("pipeline_updated", id);
        Ok(definition(row))
    }
}

fn import_definition(fields: &Fields) -> Result<CreateDefinition, Error> {
    let yaml = fields.required_text("yaml_content")?;
    let project = fields.text("project_id", true)?;
    let bad_request = |message: String| Error::detail(StatusCode::BAD_REQUEST, message);
    let value =
        decode_definition_yaml_bounded(yaml, MAX_DECODED_YAML_BYTES).map_err(bad_request)?;
    if value.get("name").is_none() {
        return Err(bad_request(
            "Invalid YAML: must be a mapping with a 'name' field".into(),
        ));
    }
    if value["type"] != "pipeline" {
        return Err(bad_request("YAML must have 'type: pipeline'".into()));
    }
    normalize(value.clone()).map_err(|error| bad_request(error.message().into()))?;
    let name = value["name"]
        .as_str()
        .ok_or_else(|| bad_request("name must be a string".into()))?;
    let project_id = project
        .map(Uuid::parse_str)
        .transpose()
        .map_err(|_| Error::internal())?;
    let version = value
        .get("version")
        .map_or_else(|| "1.0".into(), |value| pystr::str_of(&Json::from(value)));
    // Python copies the truthiness of the raw YAML field after validating its model.
    let enabled = match value.get("enabled") {
        Some(Value::Bool(enabled)) => *enabled,
        Some(Value::String(word)) => !word.is_empty(),
        Some(Value::Number(number)) => number.as_f64() != Some(0.0),
        _ => true,
    };
    Ok(CreateDefinition {
        project_id,
        name: name.into(),
        description: value["description"].as_str().map(str::to_owned),
        enabled,
        version,
        definition_json: value,
        canvas_json: None,
        source: DefinitionSource::Custom,
        tags: None,
    })
}

fn import_error(error: DomainError) -> Error {
    if error.class() == DomainErrorClass::Validation {
        Error::detail(StatusCode::BAD_REQUEST, error.message())
    } else {
        conflict_or_lookup(error)
    }
}

fn conflict_or_lookup(error: DomainError) -> Error {
    if error.class() == DomainErrorClass::Conflict {
        Error::detail(StatusCode::CONFLICT, error.message())
    } else {
        Error::lookup(&error)
    }
}

fn export(row: PipelineDefinitionRow) -> Result<Response<Body>, Error> {
    let mut body = row.definition_json;
    let name = row.name;
    body["name"] = json!(name);
    let yaml = safe_dump(&Json::from(&body), KeyOrder::Insertion);
    // The Python response encodes its attachment header as Latin-1.
    let disposition: Option<Vec<u8>> = format!("attachment; filename=\"{name}.yaml\"")
        .chars()
        .map(|character| u8::try_from(u32::from(character)).ok())
        .collect();
    let disposition = disposition
        .and_then(|bytes| HeaderValue::from_bytes(&bytes).ok())
        .ok_or_else(Error::internal)?;
    let mut response = Response::new(Body::from(yaml));
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/x-yaml"));
    headers.insert(CONTENT_DISPOSITION, disposition);
    Ok(response)
}

fn catalog() -> Value {
    let templates = [
        preset(
            "blank-pipeline",
            "Blank Pipeline",
            "Empty sequential pipeline with one step",
            "",
            json!([{"id": "step-1", "exec": "echo 'hello world'"}]),
        ),
        preset(
            "ci-pipeline",
            "CI Pipeline Template",
            "Build/test/deploy pipeline with approval gate",
            "CI pipeline with build, test, and deploy stages",
            json!([
                {"id": "build", "exec": "echo 'Building...'"},
                {"id": "test", "exec": "echo 'Running tests...'", "condition": "steps.build.success"},
                {
                    "id": "approval",
                    "exec": "echo 'Approved - deploying'",
                    "approval": {"required": true, "message": "Deploy to production?"},
                },
                {"id": "deploy", "exec": "echo 'Deploying...'"},
            ]),
        ),
    ];
    json!({"status": "success", "templates": templates, "count": templates.len()})
}

fn preset(id: &str, name: &str, description: &str, body_description: &str, steps: Value) -> Value {
    let body = json!({
        "name": "",
        "type": "pipeline",
        "description": body_description,
        "version": "1.0",
        "steps": steps,
    });
    json!({
        "id": id,
        "name": name,
        "description": description,
        "kind": "pipeline",
        "definition_json": dump_json(&body),
    })
}
