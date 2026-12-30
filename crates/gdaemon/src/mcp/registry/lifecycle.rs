//! Dormant post-commit registry decisions and results for the native MCP backend.

use anyhow::{Context, Result};
use gobby_ai::llm::{TextGenerationRequest, TextGenerationService};
use gobby_core::config::exact_key_default;
use gobby_core::family::ConfigEpoch;
use gobby_core::postgres_pool::Transaction;
use gobby_templates::prompt_loader::PromptTemplate;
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
    NeedsConfiguration(Vec<String>),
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
        || previous.template_id != current.template_id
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
    pub missing_secrets: Vec<String>,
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
                let missing_secrets: Vec<_> = names
                    .into_iter()
                    .filter(|name| secret_reference_name(name))
                    .collect();
                Self {
                    needs_configuration: true,
                    configure: missing_secrets
                        .iter()
                        .map(|name| format!("gobby secrets set {name}{scope}"))
                        .collect(),
                    missing_secrets,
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

#[derive(Clone, Copy)]
pub struct DescriptionLimits {
    prompt_bytes: usize,
    output_bytes: usize,
}

const PROMPT_BYTES_KEY: &str = "mcp_client_proxy.description_prompt_bytes";
const OUTPUT_BYTES_KEY: &str = "mcp_client_proxy.description_output_bytes";

fn positive_bytes(value: &Value) -> Option<usize> {
    usize::try_from(value.as_u64()?)
        .ok()
        .filter(|size| *size > 0)
}

impl Default for DescriptionLimits {
    fn default() -> Self {
        let size = |key| {
            exact_key_default(key)
                .and_then(positive_bytes)
                .expect("the config registry contains a positive description limit")
        };
        Self {
            prompt_bytes: size(PROMPT_BYTES_KEY),
            output_bytes: size(OUTPUT_BYTES_KEY),
        }
    }
}

impl DescriptionLimits {
    pub(crate) fn from_config(epoch: &ConfigEpoch) -> Self {
        let defaults = Self::default();
        let size = |key: &str, default| {
            epoch
                .active_values
                .get(key)
                .and_then(positive_bytes)
                .unwrap_or(default)
        };
        Self {
            prompt_bytes: size(PROMPT_BYTES_KEY, defaults.prompt_bytes),
            output_bytes: size(OUTPUT_BYTES_KEY, defaults.output_bytes),
        }
    }
}

/// Generates a description through AI-1B using the configured feature request and prompt bodies.
pub async fn describe_with_model(
    model: &TextGenerationService,
    mut request: TextGenerationRequest,
    server: &ServerRow,
    health: &ServerHealth,
    user_template: &PromptTemplate,
    system_template: Option<&PromptTemplate>,
    limits: DescriptionLimits,
) -> Option<String> {
    let templates = Templates::new();
    let render = |source: &str, values: &Map<String, Value>| {
        templates
            .render(TemplateMode::Prompt, source, values)
            .map_err(|error| error.to_string())
    };
    let system = system_template
        .and_then(|template| template.render(&Map::new(), false, Some(&render)).ok())
        .unwrap_or_else(|| "You write concise technical descriptions.".to_owned());
    describe_bounded(
        server,
        health,
        |values| user_template.render(values, false, Some(&render)).ok(),
        system,
        limits,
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
    let templates = Templates::new();
    let system = templates
        .render(TemplateMode::Prompt, system_template, &Map::new())
        .ok()?;
    describe_bounded(
        server,
        health,
        |values| {
            templates
                .render(TemplateMode::Prompt, user_template, values)
                .ok()
        },
        system,
        DescriptionLimits::default(),
        generate,
    )
    .await
}

async fn describe_bounded(
    server: &ServerRow,
    health: &ServerHealth,
    render_user: impl Fn(&Map<String, Value>) -> Option<String>,
    system: String,
    limits: DescriptionLimits,
    generate: impl AsyncFnOnce(String, String) -> Result<String>,
) -> Option<String> {
    if !server.enabled || !description_missing(server) || !health.connected {
        return None;
    }
    let mut tools_list = String::new();
    for tool in &health.full_tool_schemas {
        let Some(name) = tool.get("name").and_then(Value::as_str) else {
            continue;
        };
        let description = tool
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default();
        for piece in ["- ", name, ": ", description, "\n"] {
            tools_list.push_str(bounded_prefix(
                piece,
                limits.prompt_bytes - tools_list.len(),
            ));
        }
        if tools_list.len() == limits.prompt_bytes {
            break;
        }
    }
    if tools_list.is_empty() {
        return None;
    }

    let available = limits.prompt_bytes.checked_sub(system.len())?;
    let mut name = bounded_prefix(&server.name, available);
    let mut tools = bounded_prefix(tools_list.trim_end(), available);
    let prompt = loop {
        let input = Map::from_iter([
            ("server_name".into(), Value::String(name.to_owned())),
            ("tools_list".into(), Value::String(tools.to_owned())),
        ]);
        let Some(prompt) = render_user(&input) else {
            tracing::warn!(server_id = %server.id, "MCP server description prompt rendering failed");
            return None;
        };
        if prompt.len() <= available {
            break prompt;
        }
        if tools.is_empty() {
            return None;
        }
        tools = bounded_prefix(tools, tools.len() / 2);
        name = bounded_prefix(name, available / 2);
    };
    match generate(prompt, system).await {
        Ok(description)
            if description.len() <= limits.output_bytes && !description.trim().is_empty() =>
        {
            Some(description.trim().to_owned())
        }
        _ => {
            tracing::warn!(server_id = %server.id, "MCP server description generation failed");
            None
        }
    }
}

fn bounded_prefix(text: &str, bytes: usize) -> &str {
    let mut end = text.len().min(bytes);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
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
    let Some(current) = lock_matching_connection(transaction, server).await? else {
        return Ok(false);
    };
    if !description_missing(&current) {
        return Ok(false);
    }
    let updated = transaction.execute(
        "UPDATE mcp_servers SET description = $3, updated_at = now() WHERE id = $1 AND project_id = $2",
        &[&current.id, &current.project_id, &description.trim()],
    ).await.context("save generated MCP server description")?;
    Ok(updated == 1)
}

/// Lock the row against concurrent updates until the caller completes publication.
pub(crate) async fn lock_matching_connection(
    transaction: &Transaction<'_>,
    expected: &ServerRow,
) -> Result<Option<ServerRow>> {
    let query = format!(
        "SELECT {SERVER_COLUMNS} FROM mcp_servers \
        WHERE id = $1 AND project_id = $2 AND name = $3 FOR UPDATE"
    );
    let current = transaction
        .query_opt(
            &query,
            &[&expected.id, &expected.project_id, &expected.name],
        )
        .await
        .context("lock MCP server for publication")?;
    Ok(current
        .map(decode_server)
        .transpose()?
        .filter(|current| current.enabled && !connection_changed(expected, current)))
}
