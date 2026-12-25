use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use gobby_core::json::Json;

pub const REGENERATE: &str =
    "Edit runtime_config_registry.json and rerun with UPDATE_GCORE_CONFIG_REGISTRY=1.";

pub trait JsonExt {
    fn members(&self) -> &[(String, Json)];
    fn get(&self, name: &str) -> Option<&Json>;
    fn at(&self, name: &str) -> &Json;
    fn array(&self) -> &[Json];
    fn text(&self) -> &str;
    fn flag(&self) -> bool;
    fn index(&self) -> usize;
}

impl JsonExt for Json {
    fn members(&self) -> &[(String, Json)] {
        let Json::Object(items) = self else {
            panic!("expected object. {REGENERATE}")
        };
        items
    }

    fn get(&self, name: &str) -> Option<&Json> {
        self.members()
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value)
    }

    fn at(&self, name: &str) -> &Json {
        self.get(name)
            .unwrap_or_else(|| panic!("missing {name}. {REGENERATE}"))
    }

    fn array(&self) -> &[Json] {
        let Json::Array(items) = self else {
            panic!("expected array. {REGENERATE}")
        };
        items
    }

    fn text(&self) -> &str {
        let Json::Str(value) = self else {
            panic!("expected string. {REGENERATE}")
        };
        value
    }

    fn flag(&self) -> bool {
        let Json::Bool(value) = self else {
            panic!("expected boolean. {REGENERATE}")
        };
        *value
    }

    fn index(&self) -> usize {
        let Json::Int(value) = self else {
            panic!("expected integer. {REGENERATE}")
        };
        value.parse().expect("expected nonnegative index")
    }
}

pub struct Registry {
    pub root: Json,
}

impl Registry {
    pub fn path() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/config/runtime_config_registry.json")
    }

    pub fn load() -> Result<Self> {
        let path = Self::path();
        let raw = fs::read_to_string(&path).with_context(|| {
            format!(
                "canonical runtime config registry {}. {REGENERATE}",
                path.display()
            )
        })?;
        let root = Json::parse(&raw).with_context(|| format!("parse registry. {REGENERATE}"))?;
        Ok(Self { root })
    }

    pub fn entries(&self) -> &[Json] {
        self.root.at("entries").array()
    }

    pub fn by_key(&self) -> Vec<&Json> {
        let mut entries: Vec<_> = self.entries().iter().collect();
        entries.sort_unstable_by_key(|entry| key(entry));
        entries
    }

    pub fn validate(&self) -> Result<()> {
        let mut exact = BTreeSet::new();
        let mut sequences = BTreeSet::new();
        let mut patterns = Vec::new();
        let removed = self.root.at("removedKeys");
        for entry in self.entries() {
            let name = key(entry);
            let pattern = entry.at("pattern").flag();
            if pattern {
                for previous in &patterns {
                    ensure!(
                        !patterns_overlap(previous, entry),
                        "{name}: overlaps pattern {}. {REGENERATE}",
                        key(previous)
                    );
                }
                patterns.push(entry.clone());
            } else {
                ensure!(
                    exact.insert(name),
                    "{name}: duplicate exact key. {REGENERATE}"
                );
            }
            ensure!(
                sequences.insert(entry.at("seq").index()),
                "{name}: duplicate declaration order. {REGENERATE}"
            );
            for bootstrap in self.root.at("bootstrapPaths").array() {
                ensure!(
                    !matches_path(entry, bootstrap.text()),
                    "{name}: matches bootstrap path {}. {REGENERATE}",
                    bootstrap.text()
                );
            }
            for retired in removed.at("keys").array() {
                ensure!(
                    !matches_path(entry, retired.text()),
                    "{name}: matches removed key {}. {REGENERATE}",
                    retired.text()
                );
            }
            for section in removed.at("sections").array() {
                let section = section.text();
                let entry_parts: Vec<_> = name.split('.').collect();
                let section_parts: Vec<_> = section.split('.').collect();
                ensure!(
                    entry_parts.len() < section_parts.len()
                        || !entry_parts
                            .iter()
                            .zip(section_parts)
                            .all(|(part, literal)| {
                                *part == literal || (pattern && accepts(entry, part, literal))
                            }),
                    "{name}: lies under removed section {section}. {REGENERATE}"
                );
            }
            validate_entry(entry)?;
        }
        for pattern in &patterns {
            for name in &exact {
                ensure!(
                    !matches_path(pattern, name),
                    "{name}: matches pattern {}. {REGENERATE}",
                    key(pattern)
                );
            }
        }
        Ok(())
    }
}

pub fn key(entry: &Json) -> &str {
    entry.at("key").text()
}

pub fn fields(entry: &Json) -> &[Json] {
    entry.at("fields").array()
}

fn placeholder(part: &str) -> Option<&str> {
    part.strip_prefix('{')?.strip_suffix('}')
}

pub fn placeholders(name: &str) -> impl Iterator<Item = &str> {
    name.split('.').filter_map(placeholder)
}

pub fn references(entry: &Json) -> Vec<Json> {
    if entry.at("pattern").flag() || entry.at("type") != &Json::Str("array".into()) {
        return Vec::new();
    }
    fields(entry)
        .iter()
        .filter(|field| field.at("secrecy").text() == "reference")
        .map(|field| field.at("name").clone())
        .collect()
}

fn accepts(entry: &Json, part: &str, literal: &str) -> bool {
    match placeholder(part) {
        Some("field") if !fields(entry).is_empty() => fields(entry)
            .iter()
            .any(|field| field.at("name").text() == literal),
        Some(_) => true,
        None => false,
    }
}

fn matches_path(entry: &Json, path: &str) -> bool {
    let name = key(entry);
    if !entry.at("pattern").flag() {
        return name == path;
    }
    let path: Vec<_> = path.split('.').collect();
    name.split('.').count() == path.len()
        && name
            .split('.')
            .zip(path)
            .all(|(part, literal)| part == literal || accepts(entry, part, literal))
}

// As in the Python registry, two placeholders can overlap. A placeholder
// opposite a literal must admit that literal, including the finite field list.
fn patterns_overlap(left: &Json, right: &Json) -> bool {
    let left_parts = key(left).split('.');
    let right_parts = key(right).split('.');
    left_parts.clone().count() == right_parts.clone().count()
        && left_parts.zip(right_parts).all(|(a, b)| {
            a == b
                || match (placeholder(a), placeholder(b)) {
                    (Some(_), Some(_)) => true,
                    (Some(_), None) => accepts(left, a, b),
                    (None, Some(_)) => accepts(right, b, a),
                    (None, None) => false,
                }
        })
}

fn validate_entry(entry: &Json) -> Result<()> {
    let name = key(entry);
    let visibility = entry.at("visibility").text();
    let export = entry.at("machineExport").flag();
    let secrecy = entry.at("secrecy").text();
    ensure!(
        visibility != "restricted" || !export,
        "{name}: restricted entry is machine-exported. {REGENERATE}"
    );
    let secret_field = fields(entry)
        .iter()
        .any(|field| field.at("secrecy").text() != "none");
    ensure!(
        (secrecy == "none" && !secret_field) || (visibility != "machine" && !export),
        "{name}: secret-bearing entry has machine visibility or export. {REGENERATE}"
    );
    let payload_field = fields(entry)
        .iter()
        .any(|field| field.at("secrecy").text() == "payload");
    ensure!(
        (secrecy != "payload" && !payload_field) || visibility == "restricted",
        "{name}: payload secrecy requires restricted visibility. {REGENERATE}"
    );
    ensure!(
        references(entry).is_empty()
            || fields(entry)
                .iter()
                .filter(|field| field.at("identity").flag())
                .count()
                == 1,
        "{name}: structured reference requires exactly one identity field. {REGENERATE}"
    );

    let schema = entry.at("schema");
    let mut inferred = BTreeSet::new();
    schema_types(schema, &[], &mut inferred);
    let declared = match entry.at("type") {
        Json::Array(kinds) => kinds.iter().map(JsonExt::text).collect(),
        kind => BTreeSet::from([kind.text()]),
    };
    ensure!(
        declared == inferred,
        "{name}: declared type {declared:?} disagrees with schema {inferred:?}. {REGENERATE}"
    );
    if let Some(default) = entry.get("default") {
        let valid = if entry.at("pattern").flag() {
            // Pattern defaults describe the whole collection. An empty list is
            // the legacy representation for a pattern with no initial members.
            match default {
                Json::Array(items) => items.is_empty(),
                Json::Object(items) => items
                    .iter()
                    .all(|(_, value)| fits_schema(value, schema, &[])),
                _ => false,
            }
        } else {
            fits_schema(default, schema, &[])
        };
        ensure!(
            valid,
            "{name}: default disagrees with schema structure or type. {REGENERATE}"
        );
    }
    for field in fields(entry) {
        if let Some(default) = field.get("default") {
            ensure!(
                fits_schema(default, field.at("schema"), &[]),
                "{name}: field {} default disagrees with schema structure or type. {REGENERATE}",
                field.at("name").text()
            );
        }
    }
    Ok(())
}

fn schema_kind(schema: &Json) -> &str {
    schema.at("type").text()
}

fn resolve<'a>(schema: &Json, definitions: &'a [Json]) -> &'a Json {
    let target = schema.at("schema_ref");
    definitions
        .iter()
        .find(|definition| definition.get("ref") == Some(target))
        .expect("schema reference must resolve")
}

fn value_kind(value: &Json) -> &'static str {
    match value {
        Json::Null => "null",
        Json::Bool(_) => "boolean",
        Json::Int(_) => "integer",
        Json::Float(_) => "number",
        Json::Str(_) => "string",
        Json::Array(_) => "array",
        Json::Object(_) => "object",
    }
}

fn schema_types(schema: &Json, definitions: &[Json], out: &mut BTreeSet<&'static str>) {
    let kind = match schema_kind(schema) {
        "definitions" => {
            return schema_types(schema.at("schema"), schema.at("definitions").array(), out);
        }
        "definition-ref" => return schema_types(resolve(schema, definitions), definitions, out),
        "default" | "function-before" | "function-after" => {
            return schema_types(schema.at("schema"), definitions, out);
        }
        "nullable" => {
            out.insert("null");
            return schema_types(schema.at("schema"), definitions, out);
        }
        "union" => {
            for choice in schema.at("choices").array() {
                schema_types(choice.at("schema"), definitions, out);
            }
            return;
        }
        "literal" | "enum" => {
            let values = if schema_kind(schema) == "literal" {
                "expected"
            } else {
                "members"
            };
            out.extend(schema.at(values).array().iter().map(value_kind));
            return;
        }
        "bool" => "boolean",
        "int" => "integer",
        "float" => "number",
        "str" => "string",
        "list" => "array",
        "dict" | "model" | "dataclass" => "object",
        "any" => "any",
        _ => return,
    };
    out.insert(kind);
}

fn fits_schema(value: &Json, schema: &Json, definitions: &[Json]) -> bool {
    match schema_kind(schema) {
        "definitions" => fits_schema(value, schema.at("schema"), schema.at("definitions").array()),
        "definition-ref" => fits_schema(value, resolve(schema, definitions), definitions),
        "default" | "function-before" | "function-after" | "model" | "dataclass" => {
            fits_schema(value, schema.at("schema"), definitions)
        }
        "nullable" => *value == Json::Null || fits_schema(value, schema.at("schema"), definitions),
        "union" => schema
            .at("choices")
            .array()
            .iter()
            .any(|choice| fits_schema(value, choice.at("schema"), definitions)),
        "literal" | "enum" => {
            let expected = if schema_kind(schema) == "literal" {
                "expected"
            } else {
                "members"
            };
            schema
                .at(expected)
                .array()
                .iter()
                .any(|item| value_kind(item) == value_kind(value))
        }
        "any" => true,
        "bool" => matches!(value, Json::Bool(_)),
        "int" => matches!(value, Json::Int(_)),
        "float" => matches!(value, Json::Int(_) | Json::Float(_)),
        "str" => matches!(value, Json::Str(_)),
        "list" => {
            matches!(value, Json::Array(items) if items.iter().all(|item| fits_schema(item, schema.at("items_schema"), definitions)))
        }
        "dict" => matches!(value, Json::Object(items) if items.iter().all(|(key, item)| {
            schema.get("keys_schema").is_none_or(|kind| fits_schema(&Json::Str(key.clone()), kind, definitions))
                && schema.get("values_schema").is_none_or(|kind| fits_schema(item, kind, definitions))
        })),
        "model-fields" | "dataclass-args" => {
            matches!(value, Json::Object(_) if schema.at("fields").array().iter().all(|field| {
                let field_schema = field.at("schema");
                value.get(field.at("name").text()).map_or_else(
                    || schema_kind(field_schema) == "default",
                    |member| fits_schema(member, field_schema, definitions),
                )
            }))
        }
        _ => false,
    }
}
