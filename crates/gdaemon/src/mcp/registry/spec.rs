//! Builds the launch or dial description of a stored server row.
//!
//! Secret references in args, env values and header values resolve from the secret store, the
//! row's project first and then global. The URL is never substituted. `runtime_launch` comes
//! from the row's template. No error or `Debug` output carries a secret value.
//!
//! The builder refuses only what Python's load-to-connect path refuses (ruling 50), plus
//! websocket (map D91) and OAuth servers, which always lack a token natively for now.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::LazyLock;
use std::time::Duration;

use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_core::project::GLOBAL_PROJECT_ID;
use gobby_runtime::reserved_names::secrets_add_credentials;
use gobby_runtime::secret_write;
use gobby_runtime::secrets::SecretStore;
use regex::{Captures, Regex};
use serde_json::Value;
use uuid::Uuid;

use super::ServerRow;
use crate::mcp_client::{ServerSpec, Transport};

/// Python's `connect_timeout` default, in seconds.
const DEFAULT_CONNECT_TIMEOUT_SECS: f64 = 30.0;

/// The longest connect budget a spec carries (`u32::MAX` ms, about 49 days). Every connect is
/// already bounded by its request's deadline, since the pool takes the earlier of the two, so a
/// longer stored value changes nothing; the cap keeps that deadline sum from overflowing.
const MAX_CONNECT_TIMEOUT_MS: u64 = 4_294_967_295;

static SECRET_REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\$secret:([A-Za-z_][A-Za-z0-9_]*)").expect("MCP secret reference regexp is fixed")
});

/// Why a stored row cannot become a [`ServerSpec`]. Names servers, fields and secret names
/// only, never a value.
#[derive(Debug)]
pub enum SpecError {
    /// The row is disabled.
    Disabled { server: String },
    /// The native client serves stdio, HTTP and SSE only.
    UnsupportedTransport { server: String, transport: String },
    /// The server needs an MCP OAuth token, which the native client cannot obtain yet.
    AuthorizationRequired { server: String },
    /// A stored field is malformed or missing.
    InvalidConfig { server: String, field: &'static str },
    /// Referenced secrets are absent from both scopes, each named once in order.
    NeedsConfiguration {
        server: String,
        missing: Vec<String>,
    },
    /// A secret would bring in a placeholder that the start fills with a daemon credential.
    ReservedSecretValue { server: String, setting: String },
    /// The secret store or the template could not be read. Carries no underlying error, so no
    /// stored text or connection detail can reach a caller through it.
    Storage { server: String, what: &'static str },
}

impl SpecError {
    /// The stable machine code of this refusal.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Disabled { .. } => "disabled",
            Self::UnsupportedTransport { .. } => "unsupported_transport",
            Self::AuthorizationRequired { .. } => "authorization_required",
            Self::InvalidConfig { .. } => "invalid_config",
            Self::NeedsConfiguration { .. } => "needs_configuration",
            Self::ReservedSecretValue { .. } => "reserved_secret_value",
            Self::Storage { .. } => "storage_unavailable",
        }
    }
}

impl fmt::Display for SpecError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disabled { server } => write!(formatter, "Server '{server}' is disabled"),
            Self::UnsupportedTransport { server, transport } => write!(
                formatter,
                "Server '{server}' uses transport '{transport}', which the native client does not serve"
            ),
            Self::AuthorizationRequired { server } => {
                write!(formatter, "MCP server '{server}' needs authorization")
            }
            Self::InvalidConfig { server, field } => {
                write!(formatter, "Server '{server}' has an invalid stored {field}")
            }
            Self::NeedsConfiguration { server, missing } => write!(
                formatter,
                "Server '{server}' needs configuration: missing secret(s) {}",
                missing.join(", ")
            ),
            Self::ReservedSecretValue { server, setting } => write!(
                formatter,
                "Server '{server}' setting {setting}: a secret may not use DATABASE_URL or a \
                 variable that starts with GOBBY_"
            ),
            Self::Storage { server, what } => write!(
                formatter,
                "Server '{server}' configuration could not be read: {what} unavailable"
            ),
        }
    }
}

impl std::error::Error for SpecError {}

/// The resolved spec of `row`, refused before any secret is read when the row cannot launch.
pub async fn build_spec(
    pool: &Pool,
    secrets: &SecretStore,
    row: &ServerRow,
) -> Result<ServerSpec, SpecError> {
    Ok(build_spec_with_redactions(pool, secrets, row).await?.spec)
}

/// The transport spec and the values that must stay out of gateway responses.
pub(crate) struct ResolvedSpec {
    pub(crate) spec: ServerSpec,
    pub(crate) redactions: Vec<String>,
}

pub(crate) async fn build_spec_with_redactions(
    pool: &Pool,
    secrets: &SecretStore,
    row: &ServerRow,
) -> Result<ResolvedSpec, SpecError> {
    build_spec_with_bearer(pool, secrets, row, None).await
}

pub(crate) async fn build_spec_with_bearer(
    pool: &Pool,
    secrets: &SecretStore,
    row: &ServerRow,
    bearer: Option<String>,
) -> Result<ResolvedSpec, SpecError> {
    resolve_spec(
        row,
        bearer,
        |name: String| async move {
            secrets
                .secret_scoped(&name, Some(row.project_id))
                .await
                .map(|value| (name, value))
                .map_err(|_| ())
        },
        |template| async move {
            template_runtime_launch(pool, row.project_id, template)
                .await
                .map_err(|_| ())
        },
    )
    .await
}

/// Resolve the same connection inputs as `tx` sees them, with no upstream I/O.
pub(crate) async fn build_spec_in(
    tx: &Transaction<'_>,
    secrets: &SecretStore,
    row: &ServerRow,
    bearer: Option<String>,
) -> Result<ResolvedSpec, SpecError> {
    resolve_spec(
        row,
        bearer,
        |name: String| async move {
            secret_write::get_scoped(tx, secrets, &name, Some(row.project_id))
                .await
                .map(|value| (name, value))
                .map_err(|_| ())
        },
        |template| async move {
            let stored = tx
                .query_opt(
                    TEMPLATE_RUNTIME_LAUNCH,
                    &[&template, &row.project_id, &GLOBAL_PROJECT_ID],
                )
                .await
                .map_err(|_| ())?;
            launch_value(stored).map_err(|_| ())
        },
    )
    .await
}

pub(crate) fn parse_transport(row: &ServerRow) -> Result<Transport, SpecError> {
    match row.transport.as_str() {
        "stdio" => Ok(Transport::Stdio),
        "http" => Ok(Transport::Http),
        "sse" => Ok(Transport::Sse),
        other => Err(SpecError::UnsupportedTransport {
            server: row.name.clone(),
            transport: other.to_owned(),
        }),
    }
}

async fn resolve_spec<S, L>(
    row: &ServerRow,
    bearer: Option<String>,
    secret: impl Fn(String) -> S,
    template_launch: impl FnOnce(Uuid) -> L,
) -> Result<ResolvedSpec, SpecError>
where
    S: Future<Output = Result<(String, Option<String>), ()>> + Send,
    L: Future<Output = Result<Option<Value>, ()>> + Send,
{
    let server = || row.name.clone();
    if !row.enabled {
        return Err(SpecError::Disabled { server: server() });
    }
    let transport = parse_transport(row)?;
    if row.requires_oauth && transport != Transport::Stdio && bearer.is_none() {
        return Err(SpecError::AuthorizationRequired { server: server() });
    }

    let invalid = |field| SpecError::InvalidConfig {
        server: server(),
        field,
    };
    let args = stored(row.args.as_ref()).map_err(|()| invalid("args"))?;
    // Python passes args only to a stdio launch, so http and sse ignore them unchecked.
    let args = match (transport, args) {
        (Transport::Stdio, Some(value)) => string_list(value).ok_or_else(|| invalid("args"))?,
        _ => Vec::new(),
    };
    let env = stored(row.env.as_ref())
        .ok()
        .and_then(string_map)
        .ok_or_else(|| invalid("env"))?;
    let headers = stored(row.headers.as_ref())
        .ok()
        .and_then(string_map)
        .ok_or_else(|| invalid("headers"))?;

    let storage = |what| SpecError::Storage {
        server: server(),
        what,
    };
    // Python's order: header values, env values, args; each name once.
    let mut names: Vec<String> = Vec::new();
    let header_values = headers.iter().map(|(_, value)| value);
    let env_values = env.iter().map(|(_, value)| value);
    for text in header_values.chain(env_values).chain(&args) {
        for capture in SECRET_REFERENCE.captures_iter(text) {
            let name = &capture[1];
            if !names.iter().any(|known| known == name) {
                names.push(name.to_owned());
            }
        }
    }
    let mut values = BTreeMap::new();
    let mut missing = Vec::new();
    for name in names {
        match secret(name).await {
            Ok((name, Some(value))) => {
                values.insert(name, value);
            }
            Ok((name, None)) => missing.push(name),
            Err(_) => return Err(storage("secret store")),
        }
    }
    if !missing.is_empty() {
        return Err(SpecError::NeedsConfiguration {
            server: server(),
            missing,
        });
    }
    // One pass: a substituted value is never scanned for references again.
    let resolve = |text: &String| {
        SECRET_REFERENCE
            .replace_all(text, |capture: &Captures<'_>| values[&capture[1]].clone())
            .into_owned()
    };
    // Only a stdio start expands `${NAME}`. A placeholder the row itself holds keeps working.
    let checked = |setting: String, text: &String| {
        let resolved = resolve(text);
        if transport == Transport::Stdio && secrets_add_credentials(text, &resolved) {
            return Err(SpecError::ReservedSecretValue {
                server: server(),
                setting,
            });
        }
        Ok(resolved)
    };

    let runtime_launch = match row.template_id {
        None => None,
        Some(template) => template_launch(template)
            .await
            .map_err(|_| storage("template"))?,
    };
    let mut spec = ServerSpec {
        id: row.id.to_string(),
        transport,
        command: row.command.clone().filter(|command| !command.is_empty()),
        args: args
            .iter()
            .map(|text| checked("args".to_owned(), text))
            .collect::<Result<_, _>>()?,
        env: env
            .iter()
            .map(|(key, value)| Ok((key.clone(), checked(format!("env \"{key}\""), value)?)))
            .collect::<Result<_, SpecError>>()?,
        runtime_hook: row.runtime_hook.clone(),
        runtime_launch,
        url: row.url.clone().filter(|url| !url.is_empty()),
        headers: headers
            .iter()
            .map(|(name, value)| (name.clone(), resolve(value)))
            .collect(),
        connect_timeout_ms: connect_timeout_ms(row.connect_timeout),
    };
    let mut redactions: Vec<_> = values
        .into_values()
        .filter(|value| !value.is_empty())
        .collect();
    if let Some(bearer) = bearer {
        spec.headers
            .retain(|name, _| !name.eq_ignore_ascii_case("authorization"));
        spec.headers
            .insert("authorization".to_owned(), format!("Bearer {bearer}"));
        redactions.push(bearer);
    }
    redactions.sort_unstable_by_key(|value| std::cmp::Reverse(value.len()));
    Ok(ResolvedSpec { spec, redactions })
}

/// A stored JSON column as Python's `_loads_server_json_field` reads it: a string is parsed,
/// and an empty or null value is absent. `Err` is invalid JSON.
pub(super) fn stored(value: Option<&Value>) -> Result<Option<Value>, ()> {
    let value = match value {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(text)) if text.is_empty() => return Ok(None),
        Some(Value::String(text)) => serde_json::from_str(text).map_err(drop)?,
        Some(other) => other.clone(),
    };
    Ok(match value {
        Value::Null => None,
        Value::Array(ref items) if items.is_empty() => None,
        Value::Object(ref fields) if fields.is_empty() => None,
        other => Some(other),
    })
}

pub(super) fn string_list(value: Value) -> Option<Vec<String>> {
    let Value::Array(items) = value else {
        return None;
    };
    items
        .into_iter()
        .map(|item| match item {
            Value::String(text) => Some(text),
            _ => None,
        })
        .collect()
}

/// Entries keep their stored order, which Python's secret discovery follows.
pub(super) fn string_map(value: Option<Value>) -> Option<Vec<(String, String)>> {
    match value {
        None => Some(Vec::new()),
        Some(Value::Object(fields)) => fields
            .into_iter()
            .map(|(key, value)| match value {
                Value::String(text) => Some((key, text)),
                _ => None,
            })
            .collect(),
        Some(_) => None,
    }
}

/// Python reads `connect_timeout` without validating it on load. A zero, negative or NaN value
/// times out at once there, so it becomes 0 ms here.
fn connect_timeout_ms(stored: Option<f64>) -> u64 {
    let seconds = stored.unwrap_or(DEFAULT_CONNECT_TIMEOUT_SECS);
    if seconds.is_nan() || seconds <= 0.0 {
        return 0;
    }
    Duration::try_from_secs_f64(seconds)
        .ok()
        .and_then(|budget| u64::try_from(budget.as_millis()).ok())
        .map_or(MAX_CONNECT_TIMEOUT_MS, |ms| ms.min(MAX_CONNECT_TIMEOUT_MS))
}

/// The `runtime_launch` declaration of the row's template, read by parameters only. An absent
/// or disabled template has none.
const TEMPLATE_RUNTIME_LAUNCH: &str =
    "SELECT definition -> 'runtime_launch' FROM mcp_server_templates
    WHERE id = $1 AND project_id IN ($2, $3::text::uuid) AND enabled";

async fn template_runtime_launch(
    pool: &Pool,
    project: Uuid,
    template: Uuid,
) -> anyhow::Result<Option<Value>> {
    let row = pool
        .get()
        .await?
        .query_opt(
            TEMPLATE_RUNTIME_LAUNCH,
            &[&template, &project, &GLOBAL_PROJECT_ID],
        )
        .await?;
    launch_value(row)
}

fn launch_value(row: Option<tokio_postgres::Row>) -> anyhow::Result<Option<Value>> {
    Ok(match row {
        Some(row) => row
            .try_get::<_, Option<Value>>(0)?
            .filter(|value| !value.is_null()),
        None => None,
    })
}

#[cfg(test)]
#[path = "spec/tests.rs"]
mod tests;
