//! Dormant post-commit registry decisions and results for the native MCP backend.

use anyhow::{Context, Result};
use gobby_ai::llm::{TextGenerationRequest, TextGenerationService};
use gobby_core::postgres_pool::Transaction;
use gobby_workflows::templates::{TemplateMode, Templates};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::{SERVER_COLUMNS, ServerRow, decode_server};

#[cfg(test)]
mod tests;

/// Work to perform after a registry change commits.
#[derive(Debug, PartialEq, Eq)]
pub enum LifecycleEffect {
    None,
    Disconnect(Uuid),
    Warm { describe: bool },
}

/// Uses the exact committed row snapshots from the same admitted project.
pub fn effect(previous: Option<&ServerRow>, current: Option<&ServerRow>) -> LifecycleEffect {
    match (previous, current) {
        (None, Some(row)) if row.enabled => LifecycleEffect::Warm {
            describe: description_missing(row),
        },
        (Some(row), None) => LifecycleEffect::Disconnect(row.id),
        (Some(previous), Some(current))
            if previous.id == current.id && previous.project_id == current.project_id =>
        {
            if !previous.enabled && current.enabled {
                LifecycleEffect::Warm { describe: false }
            } else if previous.enabled != current.enabled || connection_changed(previous, current) {
                LifecycleEffect::Disconnect(previous.id)
            } else {
                LifecycleEffect::None
            }
        }
        _ => LifecycleEffect::None,
    }
}

fn connection_changed(previous: &ServerRow, current: &ServerRow) -> bool {
    previous.transport != current.transport
        || previous.url != current.url
        || previous.command != current.command
        || previous.args != current.args
        || previous.env != current.env
        || previous.headers != current.headers
        || previous.requires_oauth != current.requires_oauth
        || previous.oauth_provider != current.oauth_provider
        || previous.connect_timeout != current.connect_timeout
        || previous.runtime_hook != current.runtime_hook
}

/// The configuration and connection outcomes the registry consumes from Backend.
pub enum ListToolsOutcome {
    Connected(Vec<Value>),
    MissingSecrets { names: Vec<String>, global: bool },
    AuthorizationRequired { command: String },
    Unavailable,
}

/// Fields shared by the add response and registry health reporting.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ServerHealth {
    pub connected: bool,
    pub full_tool_schemas: Vec<Value>,
    pub needs_configuration: bool,
    pub configure: Vec<String>,
}

impl From<ListToolsOutcome> for ServerHealth {
    fn from(outcome: ListToolsOutcome) -> Self {
        match outcome {
            ListToolsOutcome::Connected(full_tool_schemas) => Self {
                connected: true,
                full_tool_schemas,
                ..Self::default()
            },
            ListToolsOutcome::MissingSecrets { names, global } => {
                let scope = if global { " --global" } else { "" };
                Self {
                    needs_configuration: true,
                    configure: names
                        .into_iter()
                        .filter(|name| secret_reference_name(name))
                        .map(|name| format!("gobby secrets set {name}{scope}"))
                        .collect(),
                    ..Self::default()
                }
            }
            ListToolsOutcome::AuthorizationRequired { command } => Self {
                needs_configuration: true,
                configure: vec![command],
                ..Self::default()
            },
            ListToolsOutcome::Unavailable => Self::default(),
        }
    }
}

fn secret_reference_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// Makes one list-tools request and derives the add response from that reply.
pub async fn warm(list_tools: impl AsyncFnOnce() -> ListToolsOutcome) -> ServerHealth {
    list_tools().await.into()
}

/// Generates a description through AI-1B using the configured feature request and prompt bodies.
pub async fn describe_with_model(
    model: &TextGenerationService,
    mut request: TextGenerationRequest,
    server: &ServerRow,
    health: &ServerHealth,
    user_template: &str,
    system_template: &str,
) -> Option<String> {
    describe(
        server,
        health,
        user_template,
        system_template,
        async |prompt, system| {
            request.prompt = prompt;
            request.system_prompt = Some(system);
            model
                .generate_result(request)
                .await
                .map(|result| result.text)
                .map_err(|_| anyhow::anyhow!("MCP server description generation failed"))
        },
    )
    .await
}

/// Renders and generates a description using the caller's configured AI generator.
pub async fn describe(
    server: &ServerRow,
    health: &ServerHealth,
    user_template: &str,
    system_template: &str,
    generate: impl AsyncFnOnce(String, String) -> Result<String>,
) -> Option<String> {
    if !server.enabled || !description_missing(server) || !health.connected {
        return None;
    }
    let tools_list = health
        .full_tool_schemas
        .iter()
        .filter_map(|tool| {
            let name = tool.get("name")?.as_str()?;
            let description = tool
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default();
            Some(format!("- {name}: {description}"))
        })
        .collect::<Vec<_>>()
        .join("\n");
    if tools_list.is_empty() {
        return None;
    }

    let templates = Templates::new();
    let input = Map::from_iter([
        ("server_name".into(), Value::String(server.name.clone())),
        ("tools_list".into(), Value::String(tools_list)),
    ]);
    // The configured prompt uses the renderer's untrusted filter on both inputs.
    let rendered = templates
        .render(TemplateMode::Prompt, user_template, &input)
        .and_then(|prompt| {
            templates
                .render(TemplateMode::Prompt, system_template, &Map::new())
                .map(|system| (prompt, system))
        });
    let Ok((prompt, system)) = rendered else {
        tracing::warn!(server_id = %server.id, "MCP server description prompt rendering failed");
        return None;
    };
    match generate(prompt, system).await {
        Ok(description) if !description.trim().is_empty() => Some(description.trim().to_owned()),
        _ => {
            tracing::warn!(server_id = %server.id, "MCP server description generation failed");
            None
        }
    }
}

fn description_missing(server: &ServerRow) -> bool {
    server.description.as_deref().is_none_or(str::is_empty)
}

/// Saves a generated description if the same committed configuration still needs one.
/// Run model generation before opening this transaction.
pub async fn save_description(
    transaction: &Transaction<'_>,
    server: &ServerRow,
    description: &str,
) -> Result<bool> {
    if !server.enabled || !description_missing(server) || description.trim().is_empty() {
        return Ok(false);
    }
    let query = format!(
        "SELECT {SERVER_COLUMNS} FROM mcp_servers \
        WHERE id = $1 AND project_id = $2 AND name = $3 FOR UPDATE"
    );
    let current = transaction
        .query_opt(&query, &[&server.id, &server.project_id, &server.name])
        .await
        .context("lock MCP server for generated description")?;
    let Some(current) = current else {
        return Ok(false);
    };
    let current = decode_server(current)?;
    if !current.enabled || !description_missing(&current) || connection_changed(server, &current) {
        return Ok(false);
    }
    let updated = transaction.execute(
        "UPDATE mcp_servers SET description = $3, updated_at = now() WHERE id = $1 AND project_id = $2",
        &[&current.id, &current.project_id, &description.trim()],
    ).await.context("save generated MCP server description")?;
    Ok(updated == 1)
}
