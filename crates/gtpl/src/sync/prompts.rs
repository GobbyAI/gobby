//! Bundled prompt definition publication.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use gobby_core::postgres_pool::Pool;
use serde_json::{Map, Value, json};
use tokio_postgres::{Client, Error, Transaction};
use uuid::Uuid;

use crate::agent_model::python::strip;
use crate::yaml;

use super::python_value::{value_repr, values_equal};
use super::revisions::database_error;

const PROMPTS_ROOT: &str = "prompts";

/// A bundled Markdown candidate and its physical install path for provenance.
pub struct PromptFile<'a> {
    pub relative_path: &'a Path,
    pub source_path: &'a Path,
    pub contents: Result<&'a str, &'a str>,
}

/// Counts and diagnostics for a complete prompt scan.
#[derive(Debug, Default)]
pub struct PromptSyncReport {
    pub synced: usize,
    pub updated: usize,
    pub skipped: usize,
    pub orphaned: usize,
    pub errors: Vec<String>,
}

/// Publish a complete scan of the existing bundled prompt directory.
pub async fn sync_bundled_prompts(pool: &Pool, files: &[PromptFile<'_>]) -> PromptSyncReport {
    let mut report = PromptSyncReport::default();
    let mut candidates: Vec<_> = files
        .iter()
        .filter_map(|file| {
            let relative = file.relative_path.strip_prefix(PROMPTS_ROOT).ok()?;
            relative
                .file_name()
                .is_some_and(|name| name.as_encoded_bytes().ends_with(b".md"))
                .then_some((relative, file))
        })
        .collect();
    candidates.sort_by_key(|(path, _)| *path);
    let mut client = match pool.get().await {
        Ok(client) => client,
        Err(error) => {
            report
                .errors
                .push(format!("Failed to open prompt registry: {error}"));
            return report;
        }
    };
    let mut on_disk = Vec::with_capacity(candidates.len());
    for (relative, file) in candidates {
        match sync_file(&mut client, relative, file).await {
            Ok((name, publication)) => {
                on_disk.push(name);
                match publication {
                    Publication::Created => report.synced += 1,
                    Publication::Updated => report.updated += 1,
                    Publication::Skipped => report.skipped += 1,
                }
            }
            Err(error) => report.errors.push(format!(
                "Failed to sync prompt '{}': {error}",
                file.source_path.display()
            )),
        }
    }
    if report.errors.is_empty() {
        match client
            .execute(
                "DELETE FROM prompts WHERE scope = 'bundled' AND project_id IS NULL
             AND NOT (name = ANY($1::text[]))",
                &[&on_disk],
            )
            .await
        {
            Ok(count) => report.orphaned = usize::try_from(count).expect("row count fits usize"),
            Err(error) => report.errors.push(format!(
                "Failed to retire prompts: {}",
                database_error(&error)
            )),
        }
    }
    report
}

enum Publication {
    Created,
    Updated,
    Skipped,
}

struct Draft<'a> {
    name: &'a str,
    description: Value,
    version: String,
    variables: Value,
    content: &'a str,
    source_path: &'a str,
}

async fn sync_file(
    client: &mut Client,
    relative: &Path,
    file: &PromptFile<'_>,
) -> Result<(String, Publication), String> {
    let contents = file.contents.map_err(str::to_owned)?;
    if relative
        .components()
        .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err("prompt path must stay within the bundle".to_owned());
    }
    let name = relative
        .components()
        .collect::<PathBuf>()
        .with_extension("")
        .into_os_string()
        .into_string()
        .map_err(|_| "prompt name is not UTF-8")?;
    let source_path = file
        .source_path
        .to_str()
        .filter(|_| file.source_path.is_absolute())
        .ok_or("prompt source must be an absolute UTF-8 path")?;
    let contents = if contents.contains('\r') {
        Cow::Owned(contents.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(contents)
    };
    let (mut metadata, body) = split_frontmatter(&contents)?;
    let variables = extract_variables(&mut metadata)?;
    let draft = Draft {
        name: &name,
        description: metadata
            .shift_remove("description")
            .unwrap_or_else(|| Value::from("")),
        version: metadata
            .get("version")
            .map_or_else(|| "1.0".to_owned(), python_text),
        variables,
        content: strip(body),
        source_path,
    };
    let txn = client
        .transaction()
        .await
        .map_err(|error| database_error(&error))?;
    match publish(&txn, &draft).await {
        Ok(publication) => {
            txn.commit().await.map_err(|error| database_error(&error))?;
            Ok((name, publication))
        }
        Err(error) => {
            let _ = txn.rollback().await;
            Err(error)
        }
    }
}

fn split_frontmatter(contents: &str) -> Result<(Map<String, Value>, &str), String> {
    if contents.starts_with("---")
        && let Some((opening, after_opening)) = contents.split_once('\n')
        && strip(opening) == "---"
    {
        let mut offset = 0;
        for line in after_opening.split_inclusive('\n') {
            if strip(line) == "---" {
                let body = &after_opening[offset + line.len()..];
                match yaml::decode(&after_opening[..offset]) {
                    Ok(Value::Object(metadata)) => return Ok((metadata, body)),
                    Ok(_) => return Ok((Map::new(), body)),
                    Err(error) if yaml::is_duplicate_key_error(&error) => {
                        return Err("duplicate mapping key in prompt frontmatter".to_owned());
                    }
                    Err(error) if error == yaml::NON_STRING_KEY => {
                        return Err("prompt frontmatter mapping keys must be strings".to_owned());
                    }
                    Err(error) => {
                        if let Some(reason) = yaml::python_accepted_refusal(&error) {
                            return Err(format!("{reason} in prompt frontmatter"));
                        }
                        break;
                    }
                }
            }
            offset += line.len();
        }
    }
    Ok((Map::new(), contents))
}

fn python_text(value: &Value) -> String {
    value
        .as_str()
        .map_or_else(|| value_repr(value), str::to_owned)
}

fn extract_variables(metadata: &mut Map<String, Value>) -> Result<Value, String> {
    let mut variables = match metadata.shift_remove("variables") {
        Some(Value::Object(variables)) => variables,
        _ => Map::new(),
    };
    for (field, required) in [("required_variables", true), ("optional_variables", false)] {
        if let Some(raw) = metadata.get(field) {
            for name in variable_names(raw)? {
                variables
                    .entry(name)
                    .or_insert_with(|| json!({"type": "str", "required": required}));
            }
        }
    }
    if let Some(Value::Object(defaults)) = metadata.shift_remove("defaults") {
        for (name, default) in defaults {
            if let Some(Value::Object(spec)) = variables.get_mut(&name) {
                spec.insert("default".to_owned(), default);
            } else {
                variables.insert(name, json!({"type": "str", "default": default}));
            }
        }
    }
    Ok(if variables.is_empty() {
        Value::Null
    } else {
        Value::Object(variables)
    })
}

fn variable_names(value: &Value) -> Result<Vec<String>, String> {
    match value {
        Value::String(text) => Ok(text
            .chars()
            .map(|character| character.to_string())
            .collect()),
        Value::Object(names) => Ok(names.keys().cloned().collect()),
        Value::Array(names) => names
            .iter()
            .map(|name| match name {
                Value::String(text) => Ok(text.clone()),
                Value::Array(_) => Err("unhashable type: 'list'".to_owned()),
                Value::Object(_) => Err("unhashable type: 'dict'".to_owned()),
                primitive => Ok(primitive.to_string()),
            })
            .collect(),
        scalar => {
            let kind = match scalar {
                Value::Null => "NoneType",
                Value::Bool(_) => "bool",
                Value::Number(number) if number.is_f64() => "float",
                _ => "int",
            };
            Err(format!("'{kind}' object is not iterable"))
        }
    }
}

async fn publish(txn: &Transaction<'_>, draft: &Draft<'_>) -> Result<Publication, String> {
    let existing = txn
        .query_opt(
            "SELECT id::text, description, content, COALESCE(NULLIF(version, ''), '1.0'),
                variables::text, source_path
         FROM prompts WHERE name = $1 AND scope = 'bundled' AND project_id IS NULL FOR UPDATE",
            &[&draft.name],
        )
        .await
        .map_err(|error| database_error(&error))?;
    let variables = (!draft.variables.is_null()).then(|| draft.variables.to_string());
    if let Some(row) = existing {
        let old_variables: Value = row
            .get::<_, Option<&str>>(4)
            .map_or(Ok(Value::Null), serde_json::from_str)
            .map_err(|error| format!("Invalid prompt registry JSON: {error}"))?;
        if draft.description.as_str() == Some(row.get::<_, &str>(1))
            && draft.content == row.get::<_, &str>(2)
            && draft.version == row.get::<_, &str>(3)
            && values_equal(&draft.variables, &old_variables)
            && Some(draft.source_path) == row.get::<_, Option<&str>>(5)
        {
            return Ok(Publication::Skipped);
        }
        let description = database_description(txn, &draft.description).await?;
        txn.execute(
            "UPDATE prompts SET description = COALESCE($2, description), content = $3, version = $4,
                 variables = $5::text::jsonb, source_path = $6, updated_at = clock_timestamp()
             WHERE id = $1::text::uuid AND scope = 'bundled' AND project_id IS NULL",
            &[&row.get::<_, &str>(0), &description, &draft.content,
              &draft.version, &variables, &draft.source_path],
        ).await.map_err(|error| database_error(&error))?;
        return Ok(Publication::Updated);
    }
    let namespace = Uuid::new_v5(&Uuid::NAMESPACE_URL, b"gobby:prompts");
    let id = Uuid::new_v5(
        &namespace,
        format!("{}:bundled:none", draft.name).as_bytes(),
    )
    .to_string();
    let description = database_description(txn, &draft.description).await?;
    let written = txn
        .execute(
            "INSERT INTO prompts (id, name, description, content, version, variables, source_path)
         VALUES ($1::text::uuid, $2, $3, $4, $5, $6::text::jsonb, $7)
         ON CONFLICT (id) DO NOTHING",
            &[
                &id,
                &draft.name,
                &description,
                &draft.content,
                &draft.version,
                &variables,
                &draft.source_path,
            ],
        )
        .await
        .map_err(|error| publication_error(draft.name, &error))?;
    if written == 0 {
        txn.execute(
            "INSERT INTO prompts (id, name, description, content, version, variables, source_path)
             VALUES (gen_random_uuid(), $1, $2, $3, $4, $5::text::jsonb, $6)",
            &[
                &draft.name,
                &description,
                &draft.content,
                &draft.version,
                &variables,
                &draft.source_path,
            ],
        )
        .await
        .map_err(|error| publication_error(draft.name, &error))?;
    }
    Ok(Publication::Created)
}

async fn database_description(
    txn: &Transaction<'_>,
    value: &Value,
) -> Result<Option<String>, String> {
    match value {
        Value::Null => Ok(None),
        Value::Array(_) => {
            let mut kinds = BTreeSet::new();
            description_kinds(value, &mut kinds);
            if kinds.len() > 1 {
                let names: Vec<_> = kinds.into_iter().collect();
                return Err(format!(
                    "cannot dump lists of mixed types; got: {}",
                    names.join(", ")
                ));
            }
            // The SQL type is selected from this closed set. PostgreSQL
            // formats arrays using the same element types as Python's writer.
            let array_type = match kinds.first().copied() {
                Some("bool") => "boolean",
                Some("float") => "double precision",
                Some("dict") => return Err(DESCRIPTION_MAPPING_ERROR.to_owned()),
                _ => "text",
            };
            let record = json!({"description": value}).to_string();
            let sql = format!(
                "SELECT description::text
                 FROM jsonb_to_record($1::text::jsonb) AS decoded(description {array_type}[])"
            );
            let row = txn
                .query_one(&sql, &[&record])
                .await
                .map_err(|error| database_error(&error))?;
            Ok(row.get(0))
        }
        Value::Number(number) if number.is_f64() => {
            let row = txn
                .query_one(
                    "SELECT ($1::text::double precision)::text",
                    &[&number.to_string()],
                )
                .await
                .map_err(|error| database_error(&error))?;
            Ok(row.get(0))
        }
        Value::Object(_) => Err(DESCRIPTION_MAPPING_ERROR.to_owned()),
        Value::String(value) => Ok(Some(value.clone())),
        scalar => Ok(Some(scalar.to_string())),
    }
}

const DESCRIPTION_MAPPING_ERROR: &str =
    "cannot adapt type 'dict' using placeholder '%s' (format: AUTO)";

fn description_kinds(value: &Value, kinds: &mut BTreeSet<&'static str>) {
    let kind = match value {
        Value::Null => return,
        Value::Array(items) => {
            for item in items {
                description_kinds(item, kinds);
            }
            return;
        }
        Value::Bool(_) => "bool",
        Value::Number(number) if number.is_f64() => "float",
        Value::Number(_) => "int",
        Value::Object(_) => "dict",
        Value::String(_) => "str",
    };
    kinds.insert(kind);
}

fn publication_error(name: &str, error: &Error) -> String {
    if error.as_db_error().and_then(|error| error.constraint())
        == Some("idx_prompts_name_scope_project")
    {
        return format!("Prompt '{name}' already exists with scope='bundled'");
    }
    database_error(error)
}
