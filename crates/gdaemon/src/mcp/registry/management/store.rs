//! Prepare and persist a management change under the serve-pool write fence.

use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::{Context, Result};
use gobby_core::embedding_generation::EmbeddingGenerationState;
use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::super::{SERVER_COLUMNS, ServerRow, decode_server, import, lifecycle, templates, write};
use super::{GLOBAL, Operation, Reply, Surface, enable_only, scope_label, secret_ref, value_text};

pub(super) struct Commit {
    pub(super) reply: Reply,
    pub(super) effects: Vec<(Uuid, lifecycle::LifecycleEffect)>,
}

impl From<Reply> for Commit {
    fn from(reply: Reply) -> Self {
        Self {
            reply,
            effects: Vec::new(),
        }
    }
}

fn with_effect(reply: Reply, before: Option<&ServerRow>, after: Option<&ServerRow>) -> Commit {
    let effect = lifecycle::effect(before, after);
    let id = after.or(before).map(|row| row.id);
    Commit {
        reply,
        effects: id
            .filter(|_| effect != lifecycle::LifecycleEffect::None)
            .map(|id| (id, effect))
            .into_iter()
            .collect(),
    }
}

pub(super) async fn project_exists(pool: &Pool, id: Uuid) -> Result<bool> {
    let found = pool
        .get()
        .await?
        .query_opt("SELECT id FROM projects WHERE id = $1", &[&id])
        .await?;
    Ok(found.is_some())
}

pub(super) async fn template_names(pool: &Pool, ids: &[Uuid]) -> Result<BTreeMap<Uuid, String>> {
    if ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let rows = pool
        .get()
        .await?
        .query(
            "SELECT id, name FROM mcp_server_templates WHERE id = ANY($1)",
            &[&ids],
        )
        .await?;
    rows.into_iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .collect()
}

pub(super) async fn mutate(
    pool: Arc<Pool>,
    operation: Operation,
    surface: Surface,
    project: Uuid,
    name: String,
    body: Map<String, Value>,
) -> Result<Commit> {
    let mutation_pool = Arc::clone(&pool);
    pool.fenced_transaction(None, async move |transaction| {
        let write: BoxFut<'_, Result<Commit>> = Box::pin(async move {
            match operation {
                Operation::Add => add(transaction, project, &body).await,
                Operation::Update | Operation::Patch => {
                    update(transaction, project, &name, operation, &body).await
                }
                Operation::Remove => {
                    remove(transaction, &mutation_pool, project, &name, surface).await
                }
                Operation::Import => import_project(transaction, project, &body).await,
                Operation::List => unreachable!("list does not mutate the registry"),
            }
        });
        write.await
    })
    .await
}

async fn exact_row(
    transaction: &Transaction<'_>,
    project: Uuid,
    name: &str,
) -> Result<Option<ServerRow>> {
    let query = format!(
        "SELECT {SERVER_COLUMNS} FROM mcp_servers
         WHERE project_id = $1 AND lower(name) = lower($2) FOR UPDATE"
    );
    transaction
        .query_opt(&query, &[&project, &name])
        .await
        .context("lock the exact scoped MCP server")?
        .map(decode_server)
        .transpose()
}

async fn template_id(
    transaction: &Transaction<'_>,
    project: Uuid,
    name: &str,
) -> Result<Option<Uuid>> {
    let template = transaction
        .query_opt(
            "SELECT id FROM mcp_server_templates
             WHERE name = $1 AND project_id IN ($2, $3)
             ORDER BY (project_id = $2) DESC LIMIT 1",
            &[&name, &project, &GLOBAL],
        )
        .await?;
    template
        .map(|row| row.try_get(0))
        .transpose()
        .context("read MCP template ID")
}

async fn template_label(transaction: &Transaction<'_>, id: Option<Uuid>) -> Result<Option<String>> {
    let Some(id) = id else { return Ok(None) };
    let template = transaction
        .query_opt(
            "SELECT name FROM mcp_server_templates WHERE id = $1",
            &[&id],
        )
        .await?;
    template
        .map(|row| row.try_get(0))
        .transpose()
        .context("read MCP template label")
}

async fn add(
    transaction: &Transaction<'_>,
    project: Uuid,
    body: &Map<String, Value>,
) -> Result<Commit> {
    let Some(name) = value_text(body, "name") else {
        return Ok(Reply::invalid("Required field: name (string)").into());
    };
    let name = name.trim().to_lowercase();
    let template = value_text(body, "template");
    let mut row = ServerRow {
        id: Uuid::new_v4(),
        project_id: project,
        name,
        transport: String::new(),
        url: None,
        command: None,
        args: None,
        env: None,
        headers: None,
        enabled: true,
        description: None,
        requires_oauth: false,
        oauth_provider: None,
        connect_timeout: Some(30.0),
        template_id: None,
        template_values: None,
        runtime_hook: None,
    };
    if let Err(error) = fields(&mut row, body) {
        return Ok(Reply::invalid(error).into());
    }
    let template_health = if let Some(template) = template {
        let Some(id) = template_id(transaction, project, template).await? else {
            return Ok(Reply::failure("MCP server template not found").into());
        };
        row.template_id = Some(id);
        let names = match expand(transaction, &mut row, body).await {
            Ok(names) => names,
            Err(reply) => return Ok(reply.into()),
        };
        if names.is_empty() {
            lifecycle::ServerHealth::default()
        } else {
            lifecycle::ListToolsOutcome::MissingSecrets {
                names,
                global: project == GLOBAL,
            }
            .into()
        }
    } else {
        lifecycle::ServerHealth::default()
    };
    if !valid(&row) {
        return Ok(Reply::invalid("Invalid MCP server transport or connection settings").into());
    }
    if let Some(refusal) = write::reserved_refusal(&row) {
        return Ok(Reply::invalid(refusal).into());
    }
    if !write::create(transaction, &row).await? {
        let Some(existing) = exact_row(transaction, project, &row.name).await? else {
            return Ok(Reply::unavailable().into());
        };
        let label = template_label(transaction, existing.template_id).await?;
        return Ok(Reply::ok(json!({
            "success": false, "error": "duplicate",
            "name": existing.name, "id": existing.id,
            "scope": scope_label(project), "template": label
        }))
        .into());
    }
    let reply = Reply::ok(json!({
        "success": true, "message": format!("Server {} added successfully", row.name),
        "connected": false, "name": row.name, "id": row.id, "scope": scope_label(project),
        "template": template, "missing_secrets": template_health.missing_secrets,
        "needs_configuration": template_health.needs_configuration, "configure": template_health.configure
    }));
    if template_health.needs_configuration {
        let effects = if row.enabled {
            vec![(
                row.id,
                lifecycle::LifecycleEffect::NeedsConfiguration(template_health.missing_secrets),
            )]
        } else {
            Vec::new()
        };
        return Ok(Commit { reply, effects });
    }
    Ok(with_effect(reply, None, Some(&row)))
}

async fn update(
    transaction: &Transaction<'_>,
    project: Uuid,
    name: &str,
    operation: Operation,
    body: &Map<String, Value>,
) -> Result<Commit> {
    let Some(before) = exact_row(transaction, project, name).await? else {
        return Ok(Reply::unknown(name).into());
    };
    let mut row = before.clone();
    if row.template_id.is_some() {
        let owned = [
            "transport",
            "url",
            "command",
            "args",
            "env",
            "headers",
            "connect_timeout",
        ];
        let supplied: Vec<_> = owned
            .into_iter()
            .filter(|field| body.contains_key(*field))
            .collect();
        if !supplied.is_empty() {
            let mut reply = Reply::invalid("template_owned_fields");
            reply.body["detail"]["fields"] = json!(supplied);
            return Ok(reply.into());
        }
    }
    if let Err(error) = fields(&mut row, body) {
        return Ok(Reply::invalid(error).into());
    }
    if row.template_id.is_some()
        && body.contains_key("values")
        && let Err(reply) = expand(transaction, &mut row, body).await
    {
        return Ok(reply.into());
    }
    if !valid(&row) {
        return Ok(Reply::invalid("Invalid MCP server transport or connection settings").into());
    }
    // An entry from before the rule can still be switched on and off.
    let switch = operation == Operation::Patch && enable_only(body);
    if !switch && let Some(refusal) = write::reserved_refusal(&row) {
        return Ok(Reply::invalid(refusal).into());
    }
    if !write::update(transaction, &row).await? {
        return Ok(Reply::unknown(name).into());
    }
    let body = if switch {
        json!({"success": true, "name": name, "enabled": row.enabled})
    } else {
        let template = template_label(transaction, row.template_id).await?;
        json!({"success": true, "name": row.name, "id": row.id, "template": template})
    };
    Ok(with_effect(Reply::ok(body), Some(&before), Some(&row)))
}

async fn remove(
    transaction: &Transaction<'_>,
    pool: &Arc<Pool>,
    project: Uuid,
    name: &str,
    surface: Surface,
) -> Result<Commit> {
    let missing = || match surface {
        Surface::Http => Reply::unknown(name),
        Surface::Tool => Reply::failure(format!("Server '{name}' not found")),
    };
    let Some(row) = exact_row(transaction, project, name).await? else {
        return Ok(missing().into());
    };
    let journal = EmbeddingGenerationState::new(Arc::clone(pool));
    if !write::remove(transaction, &journal, project, &row.name, row.id).await? {
        return Ok(missing().into());
    }
    let body = match surface {
        Surface::Http => json!({"success": true, "message": format!("Removed MCP server: {name}")}),
        Surface::Tool => {
            json!({"success": true, "id": row.id, "message": format!("Server {name} removed")})
        }
    };
    Ok(with_effect(Reply::ok(body), Some(&row), None))
}

async fn import_project(
    transaction: &Transaction<'_>,
    target: Uuid,
    body: &Map<String, Value>,
) -> Result<Commit> {
    let Some(selector) = value_text(body, "from_project") else {
        return Ok(Reply::invalid("Required field: from_project").into());
    };
    let id = Uuid::try_parse(selector).ok();
    let source = transaction
        .query_opt(
            "SELECT id, name FROM projects WHERE name = $1 OR id = $2
             ORDER BY (name = $1) DESC LIMIT 1",
            &[&selector, &id],
        )
        .await?;
    let Some(source) = source else {
        let available: Vec<String> = transaction
            .query("SELECT name FROM projects ORDER BY name", &[])
            .await?
            .into_iter()
            .map(|row| row.get(0))
            .collect();
        return Ok(Reply::ok(json!({
            "success": false,
            "error": format!("Project '{selector}' not found"),
            "available_projects": available
        }))
        .into());
    };
    let source_id: Uuid = source.try_get(0)?;
    let source_name: String = source.try_get(1)?;
    let names = match body.get("servers").filter(|value| !value.is_null()) {
        Some(value) => match serde_json::from_value::<Vec<String>>(value.clone()) {
            Ok(names) => names,
            Err(_) => return Ok(Reply::invalid("servers must be a list of names").into()),
        },
        None => Vec::new(),
    };
    let report = match import::import_from_project(transaction, source_id, target, &names).await {
        Ok(report) => report,
        Err(error) => match error.downcast_ref::<import::ProjectSelectionError>() {
            Some(import::ProjectSelectionError::Empty) => {
                return Ok(Reply::failure(format!(
                    "No MCP servers found in project '{source_name}'"
                ))
                .into());
            }
            Some(import::ProjectSelectionError::NoMatch) => {
                return Ok(Reply::ok(json!({
                    "success": false,
                    "error": format!("None of the specified servers found in project '{source_name}'"),
                    "requested": names
                }))
                .into());
            }
            None => return Err(error),
        },
    };
    let mut message = format!(
        "Imported {} server(s) from project '{}'",
        report.imported.len(),
        source_name
    );
    let mut result = json!({
        "success": !report.imported.is_empty() || report.failed.is_empty(),
        "imported": report.imported
    });
    if !report.skipped.is_empty() {
        message.push_str(&format!(" (skipped {} existing)", report.skipped.len()));
        result["skipped"] = json!(report.skipped);
    }
    if !report.failed.is_empty() {
        result["failed"] = json!(
            report
                .failed
                .into_iter()
                .map(|(name, _)| {
                    json!({"name": name, "error": "Invalid stored MCP server configuration"})
                })
                .collect::<Vec<_>>()
        );
    }
    result["message"] = json!(message);
    Ok(Commit {
        reply: Reply::ok(result),
        effects: report.effects,
    })
}

async fn expand(
    transaction: &Transaction<'_>,
    row: &mut ServerRow,
    body: &Map<String, Value>,
) -> Result<Vec<String>, Reply> {
    let supplied = body.get("values").filter(|value| !value.is_null());
    let values = match supplied {
        Some(values) => serde_json::from_value::<BTreeMap<String, String>>(values.clone())
            .map_err(|_| Reply::invalid("MCP template values must be strings"))?,
        None => BTreeMap::new(),
    };
    templates::expand_instance(transaction, row, &values)
        .await
        .map_err(|_| {
            let mut reply = Reply::invalid("template_values_invalid");
            reply.body["detail"]["message"] = json!("MCP template values are invalid");
            reply
        })
}

fn valid(row: &ServerRow) -> bool {
    write::validate_transport(&row.transport).is_ok()
        && write::validated_url(row).is_ok()
        && match row.transport.as_str() {
            "stdio" => row
                .command
                .as_ref()
                .is_some_and(|command| !command.trim().is_empty()),
            _ => row.url.as_ref().is_some_and(|url| !url.trim().is_empty()),
        }
}

fn fields(row: &mut ServerRow, body: &Map<String, Value>) -> Result<(), &'static str> {
    if let Some(value) = body.get("transport") {
        row.transport = value
            .as_str()
            .ok_or("transport must be a string")?
            .to_owned();
    }
    for (key, field) in [
        ("url", &mut row.url),
        ("command", &mut row.command),
        ("description", &mut row.description),
        ("oauth_provider", &mut row.oauth_provider),
    ] {
        if let Some(value) = body.get(key) {
            *field = match value {
                Value::Null => None,
                Value::String(text) => Some(text.clone()),
                _ => return Err("MCP text fields must be strings"),
            };
        }
    }
    if let Some(value) = body.get("args") {
        if !value.is_null()
            && !value
                .as_array()
                .is_some_and(|args| args.iter().all(Value::is_string))
        {
            return Err("MCP arguments must be strings");
        }
        row.args = (!value.is_null()).then(|| value.clone());
    }
    for (key, field) in [("env", &mut row.env), ("headers", &mut row.headers)] {
        if let Some(value) = body.get(key) {
            if !value.is_null()
                && !value.as_object().is_some_and(|values| {
                    values
                        .values()
                        .all(|value| value.as_str().is_some_and(secret_ref))
                })
            {
                return Err("MCP environment and header values must be secret references");
            }
            *field = (!value.is_null()).then(|| value.clone());
        }
    }
    for (key, field) in [
        ("enabled", &mut row.enabled),
        ("requires_oauth", &mut row.requires_oauth),
    ] {
        if let Some(value) = body.get(key) {
            *field = value.as_bool().ok_or("MCP flags must be booleans")?;
        }
    }
    if let Some(value) = body.get("connect_timeout") {
        row.connect_timeout = Some(
            value
                .as_f64()
                .filter(|timeout| timeout.is_finite() && *timeout > 0.0)
                .ok_or("connect_timeout must be a finite positive number")?,
        );
    }
    Ok(())
}
