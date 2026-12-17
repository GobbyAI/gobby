use std::collections::HashMap;

use serde_json::Value;

const METHODS: [&str; 8] = [
    "get", "put", "post", "delete", "options", "head", "patch", "trace",
];
const SUCCESS_CODES: [&str; 4] = ["200", "201", "202", "204"];
const JSON_MEDIA: [&str; 5] = [
    "application/json",
    "application/vnd.api+json",
    "application/hal+json",
    "application/ld+json",
    "text/json",
];
// FastMCP truncates the base name before adding its collision suffix.
const TOOL_NAME_LIMIT: usize = 56;
const MAX_REF_DEPTH: usize = 32;

/// The admitted OpenAPI document indexed by tool name. References stay local to the document.
pub struct SchemaIndex {
    document: Value,
    tools: HashMap<String, (String, &'static str)>,
}

impl SchemaIndex {
    pub fn new(document: Value) -> Self {
        let mut tools = HashMap::new();
        let mut counts = HashMap::new();
        if let Some(paths) = document.get("paths").and_then(Value::as_object) {
            for (path, item) in paths {
                for method in METHODS {
                    let Some(operation) =
                        item.get(method).filter(|operation| operation.is_object())
                    else {
                        continue;
                    };
                    let base = tool_base_name(operation, method, path);
                    let count = counts.entry(base.clone()).or_insert(0_usize);
                    *count += 1;
                    let name = if *count == 1 {
                        base
                    } else {
                        format!("{base}_{count}")
                    };
                    // Operations with no usable response still consume their FastMCP name.
                    if response_schema(operation, &document).is_some() {
                        tools.insert(name, (path.clone(), method));
                    }
                }
            }
        }
        Self { document, tools }
    }

    pub(super) fn schema_for(&self, tool: &str) -> Option<&Value> {
        let (path, method) = self.tools.get(tool)?;
        let operation = self.document.get("paths")?.get(path)?.get(*method)?;
        response_schema(operation, &self.document)
    }

    pub(super) fn document(&self) -> &Value {
        &self.document
    }
}

fn tool_base_name(operation: &Value, method: &str, path: &str) -> String {
    let id = operation
        .get("operationId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty());
    if let Some(id) = id {
        return slugify(id.split_once("__").map_or(id, |(prefix, _)| prefix));
    }
    if let Some(summary) = operation
        .get("summary")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return slugify(summary);
    }
    slugify(&format!("{method}_{path}"))
}

fn slugify(input: &str) -> String {
    let mut slug = String::new();
    let mut separator = false;
    for character in input.chars() {
        if character.is_ascii_alphanumeric() {
            if separator {
                slug.push('_');
            }
            slug.push(character);
            separator = false;
            if slug.len() >= TOOL_NAME_LIMIT {
                slug.truncate(TOOL_NAME_LIMIT);
                break;
            }
        } else if character.is_whitespace() || matches!(character, '_' | '-' | '.') {
            separator = !slug.is_empty();
        }
    }
    slug
}

fn response_schema<'a>(operation: &'a Value, document: &'a Value) -> Option<&'a Value> {
    let responses = operation.get("responses")?.as_object()?;
    let response = SUCCESS_CODES
        .iter()
        .find_map(|code| responses.get(*code))
        .or_else(|| {
            responses
                .iter()
                .find_map(|(code, response)| code.starts_with('2').then_some(response))
        })?;
    let content = resolve(response, document).get("content")?.as_object()?;
    let media = JSON_MEDIA
        .iter()
        .find_map(|kind| content.get(*kind))
        .or_else(|| content.values().next())?;
    media.get("schema").filter(|schema| schema.is_object())
}

pub(super) fn resolve<'a>(mut schema: &'a Value, document: &'a Value) -> &'a Value {
    for _ in 0..MAX_REF_DEPTH {
        let Some(pointer) = schema
            .get("$ref")
            .and_then(Value::as_str)
            .and_then(|reference| reference.strip_prefix("#/"))
        else {
            break;
        };
        // Match Python's local object-only pointer traversal. External refs never trigger I/O.
        let target = pointer.split('/').try_fold(document, |node, part| {
            node.as_object()?
                .get(&part.replace("~1", "/").replace("~0", "~"))
        });
        let Some(target) = target.filter(|target| target.is_object()) else {
            break;
        };
        schema = target;
    }
    schema
}

pub(super) fn primary_type(schema: &Value) -> Option<&str> {
    match schema.get("type") {
        Some(Value::String(kind)) => (kind != "null").then_some(kind.as_str()),
        Some(Value::Array(kinds)) => kinds
            .iter()
            .find_map(|kind| kind.as_str().filter(|kind| *kind != "null")),
        _ if schema.get("properties").is_some() || schema.get("additionalProperties").is_some() => {
            Some("object")
        }
        _ if schema.get("items").is_some() => Some("array"),
        _ => None,
    }
}

pub(super) fn union_branches(schema: &Value) -> &[Value] {
    schema
        .get("anyOf")
        .and_then(Value::as_array)
        .filter(|branches| !branches.is_empty())
        .or_else(|| schema.get("oneOf").and_then(Value::as_array))
        .map_or(&[], Vec::as_slice)
}
