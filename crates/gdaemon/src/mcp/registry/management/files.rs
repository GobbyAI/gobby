//! The user's MCP server files: each YAML file names a template and its values, and is
//! published as one registry row. Rows are never deleted here.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Result, ensure};
use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_templates::decode_definition_yaml;
use gobby_templates::sync::mcp_templates::collect_yaml;
use serde_json::Value;
use uuid::Uuid;

use super::super::{ServerRow, templates, write};
use super::{GLOBAL, store};

#[derive(Debug, Default)]
pub(crate) struct Report {
    pub(crate) synced: usize,
    pub(crate) updated: usize,
    pub(crate) errors: Vec<String>,
    pub(crate) stored: Vec<Stored>,
}

/// A published row. `project` is absent for a server of every project.
#[derive(Debug)]
pub(crate) struct Stored {
    pub(crate) id: Uuid,
    pub(crate) project: Option<Uuid>,
    created: bool,
}

struct ServerFile {
    name: String,
    template: String,
    values: BTreeMap<String, String>,
    description: Option<String>,
    enabled: bool,
}

/// Publishes the files of every folder, each in the scope of its folder.
pub(crate) async fn publish(pool: &Pool, folders: &[(&Path, Option<Uuid>)]) -> Report {
    let mut report = Report::default();
    for (folder, project) in folders {
        if !folder.exists() {
            continue;
        }
        let mut files = Vec::new();
        if let Err(error) = collect_yaml(folder, &mut files) {
            report.errors.push(format!(
                "Failed to read instance root '{}': {error}",
                folder.display()
            ));
            continue;
        }
        files.sort();
        for path in files {
            match publish_file(pool, &path, *project).await {
                Ok(stored) => {
                    if stored.created {
                        report.synced += 1;
                    } else {
                        report.updated += 1;
                    }
                    report.stored.push(stored);
                }
                Err(error) => report.errors.push(error),
            }
        }
    }
    report
}

async fn publish_file(pool: &Pool, path: &Path, project: Option<Uuid>) -> Result<Stored, String> {
    let file = read(path)?;
    pool.transaction(None, async |transaction| {
        store_row(transaction, project, &file).await
    })
    .await
    // The error can hold the text of a pool or PostgreSQL error.
    .unwrap_or_else(|_: anyhow::Error| Err(format!("Instance '{}' could not be stored", file.name)))
}

fn read(path: &Path) -> Result<ServerFile, String> {
    let shown = path.display();
    let raw = std::fs::read_to_string(path)
        .map_err(|error| error.to_string())
        .and_then(|text| decode_definition_yaml(&text))
        .map_err(|error| format!("Failed to parse instance '{shown}': {error}"))?;
    let Value::Object(raw) = raw else {
        return Err(format!("Instance '{shown}' must be a mapping"));
    };
    let template = raw
        .get("template")
        .and_then(Value::as_str)
        .filter(|template| !template.is_empty())
        .ok_or_else(|| format!("Instance '{shown}' is missing template"))?;
    let name = match raw.get("name") {
        None | Some(Value::Null) => path.file_stem().and_then(|stem| stem.to_str()),
        Some(name) => name.as_str(),
    }
    .filter(|name| !name.is_empty())
    .ok_or_else(|| format!("Instance '{shown}' has an invalid name"))?;
    let mut values = BTreeMap::new();
    match raw.get("values") {
        None | Some(Value::Null) => {}
        Some(Value::Object(raw)) => {
            for (key, value) in raw {
                let text = match value {
                    Value::String(text) => text.clone(),
                    Value::Bool(_) | Value::Number(_) => value.to_string(),
                    Value::Null | Value::Array(_) | Value::Object(_) => {
                        return Err(format!(
                            "Instance '{shown}' value '{key}' must be text, a number, true or \
                             false"
                        ));
                    }
                };
                values.insert(key.clone(), text);
            }
        }
        Some(_) => return Err(format!("Instance '{shown}' values must be a mapping")),
    }
    let enabled = match raw.get("enabled") {
        None => true,
        Some(Value::Bool(enabled)) => *enabled,
        Some(_) => {
            return Err(format!(
                "Instance '{shown}' has an invalid enabled value: expected true or false"
            ));
        }
    };
    Ok(ServerFile {
        name: name.to_lowercase(),
        template: template.to_owned(),
        values,
        description: raw
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_owned),
        enabled,
    })
}

/// The inner error is a refusal, which comes before any write.
async fn store_row(
    transaction: &Transaction<'_>,
    project: Option<Uuid>,
    file: &ServerFile,
) -> Result<Result<Stored, String>> {
    let scope = project.unwrap_or(GLOBAL);
    let template = transaction
        .query_opt(
            "SELECT id, enabled, project_id::text FROM mcp_server_templates
             WHERE name = $1 AND project_id IN ($2, $3)
             ORDER BY (project_id = $2) DESC LIMIT 1",
            &[&file.template, &scope, &GLOBAL],
        )
        .await?;
    let Some(template) = template else {
        return Ok(Err(format!("Unknown template '{}'", file.template)));
    };
    if !template.try_get::<_, bool>(1)? {
        return Ok(Err(format!(
            "template_disabled: template '{}' is disabled in scope {}",
            file.template,
            template.try_get::<_, String>(2)?
        )));
    }
    let existing = store::exact_row(transaction, scope, &file.name).await?;
    let created = existing.is_none();
    // The file does not name the sign-in fields, so an existing row keeps its own.
    let (id, name, requires_oauth, oauth_provider) = match existing {
        Some(row) => (row.id, row.name, row.requires_oauth, row.oauth_provider),
        None => (Uuid::new_v4(), file.name.clone(), false, None),
    };
    let mut row = ServerRow {
        id,
        project_id: scope,
        name,
        transport: String::new(),
        url: None,
        command: None,
        args: None,
        env: None,
        headers: None,
        enabled: file.enabled,
        description: file.description.clone(),
        requires_oauth,
        oauth_provider,
        connect_timeout: None,
        template_id: Some(template.try_get(0)?),
        template_values: None,
        runtime_hook: None,
    };
    if let Err(error) = templates::expand_instance(transaction, &mut row, &file.values).await {
        return Ok(Err(format!(
            "Failed to expand instance '{}' from template '{}': {error}",
            file.name, file.template
        )));
    }
    if !store::valid(&row) {
        return Ok(Err(format!(
            "Instance '{}' has invalid MCP server transport or connection settings",
            file.name
        )));
    }
    if let Some(refusal) = write::reserved_refusal(&row) {
        return Ok(Err(format!("Instance '{}': {refusal}", file.name)));
    }
    let written = if created {
        write::create(transaction, &row).await?
    } else {
        write::update(transaction, &row).await?
    };
    ensure!(written, "the MCP server row changed during the write");
    Ok(Ok(Stored {
        id,
        project,
        created,
    }))
}
