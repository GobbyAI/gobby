//! The caller's agent definition for a closure snapshot: the session's enabled installed
//! definition (`session_agent_definition`, `src/gobby/workflows/agent_resolver.py:22-44`), or
//! for no session and the operator's own terminal the `default` selector (`resolve_agent`,
//! `agent_resolver.py:127-177`, used by `closure_snapshot.py:187-209`).

use gobby_core::json::{CANONICAL, Json, Style, dumps};
use gobby_core::postgres_pool::Transaction;
use gobby_templates::agent_model::{AgentDefinitionBody, InputMode};
use gobby_templates::{EffectiveAgentDefinition, read_named_agent_definition_in};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{CloseRefusal, row_error};

const AGENT_TYPE: &str = "_agent_type";
const DEFAULT_AGENT: &str = "default";
const NO_DEFINITION: &str = "closure requires an enabled installed agent definition";
const UNREADABLE: &str = "closure agent definition could not be read";
/// Python's `json.dumps(..., sort_keys=True)`: default separators.
const SORTED: Style = Style {
    ensure_ascii: true,
    compact: false,
    sort_keys: true,
    allow_nan: true,
};

/// The stored session fields a closure reads (`SessionManager.get`).
pub(super) struct Session {
    pub id: Uuid,
    pub project_id: Option<String>,
    pub machine_id: Option<String>,
    agent_run_id: Option<String>,
    agent_depth: Option<i32>,
}

impl Session {
    pub(super) async fn read(tx: &Transaction<'_>, id: Uuid) -> Result<Option<Self>, CloseRefusal> {
        let Some(row) = tx
            .query_opt(
                "SELECT project_id::text, machine_id::text, agent_run_id::text, agent_depth
                 FROM sessions WHERE id = $1",
                &[&id],
            )
            .await?
        else {
            return Ok(None);
        };
        Ok(Some(Self {
            id,
            project_id: row.try_get(0).map_err(row_error)?,
            machine_id: row.try_get(1).map_err(row_error)?,
            agent_run_id: row.try_get(2).map_err(row_error)?,
            agent_depth: row.try_get(3).map_err(row_error)?,
        }))
    }
}

/// The selected definition with its normalized body and content digest.
pub(super) struct Resolved {
    pub name: String,
    pub digest: String,
    pub capabilities: Vec<String>,
    /// The normalized body (`model_dump(mode="json")`); it can hold a plaintext credential.
    pub agent: Value,
    /// Whether a session's own definition binds it to task protections. The `default`
    /// fallback never does (`_lifecycle_close.py:92-105`).
    pub respects_protections: bool,
}

/// `prepare_closure`'s definition step for `session` closing a task of `task_project`.
pub(super) async fn resolve(
    tx: &Transaction<'_>,
    session: Option<&Session>,
    task_project: Uuid,
) -> Result<Resolved, CloseRefusal> {
    if let Some(session) = session {
        let role = agent_type(tx, session.id).await?;
        if let Some(resolved) = session_definition(tx, session, role.as_ref()).await? {
            return Ok(resolved);
        }
        if !is_operator(session, role.as_ref()) {
            return Err(CloseRefusal::SnapshotUnavailable(NO_DEFINITION));
        }
    }
    fallback(tx, task_project).await
}

/// `is_operator_session`: an unspawned, unseated terminal.
fn is_operator(session: &Session, role: Option<&Value>) -> bool {
    session.agent_run_id.as_deref().is_none_or(str::is_empty)
        && session.agent_depth.is_none_or(|depth| depth == 0)
        && role.is_none_or(|role| role.is_null() || role == DEFAULT_AGENT)
}

async fn session_definition(
    tx: &Transaction<'_>,
    session: &Session,
    role: Option<&Value>,
) -> Result<Option<Resolved>, CloseRefusal> {
    let Some(name) = role.and_then(Value::as_str).filter(|name| !name.is_empty()) else {
        return Ok(None);
    };
    let Some(project) = session.project_id.as_deref().and_then(|id| id.parse().ok()) else {
        return Ok(None);
    };
    let Some(row) = read(tx, name, project).await?.filter(|row| row.enabled) else {
        return Ok(None);
    };
    let digest = sha256(&dumps(
        &Json::from(&Value::Object(row.body.clone())),
        CANONICAL,
    ));
    let mut body = row.body;
    body.insert("name".to_owned(), json!(row.identity.name));
    let Ok(valid) = AgentDefinitionBody::validate(Value::Object(body), InputMode::IgnoreExtras)
    else {
        return Ok(None);
    };
    let agent = valid.normalized().clone();
    let respects_protections = agent["respect_task_protections"] == true;
    Ok(Some(resolved(
        row.identity.name,
        digest?,
        agent,
        respects_protections,
    )))
}

/// `resolve_agent("default", project_id=task.project_id)`: the stored row, enabled or not,
/// else the built-in body, with an `inherit` provider resolved to `claude`.
async fn fallback(tx: &Transaction<'_>, task_project: Uuid) -> Result<Resolved, CloseRefusal> {
    let stored = match read(tx, DEFAULT_AGENT, task_project).await? {
        Some(row) if row.body.contains_key("terminal_backend") => {
            return Err(CloseRefusal::SnapshotUnavailable(UNREADABLE));
        }
        Some(row) => {
            let mut body = row.body;
            body.entry("name").or_insert(json!(row.identity.name));
            AgentDefinitionBody::validate(Value::Object(body), InputMode::IgnoreExtras).ok()
        }
        None => None,
    };
    let body = match stored {
        Some(body) => body,
        None => AgentDefinitionBody::validate(builtin_default(), InputMode::IgnoreExtras)
            .map_err(|_| CloseRefusal::SnapshotUnavailable(UNREADABLE))?,
    };
    let mut agent = body.normalized().clone();
    if agent["provider"] == "inherit" {
        agent["provider"] = json!("claude");
    }
    let name = agent["name"].as_str().unwrap_or(DEFAULT_AGENT).to_owned();
    let digest = sha256(&dumps(&Json::from(&agent), SORTED));
    Ok(resolved(name, digest?, agent, false))
}

/// The body `resolve_agent` gives an unstored `default` (`agent_resolver.py:168-176`).
fn builtin_default() -> Value {
    json!({
        "name": DEFAULT_AGENT,
        "workflows": {"rule_selectors": {"include": ["tag:default"]}},
        "prompts": {"agent": "Work from the supplied task prompt."},
    })
}

fn resolved(name: String, digest: String, agent: Value, respects_protections: bool) -> Resolved {
    let capabilities = agent["capabilities"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    Resolved {
        name,
        digest,
        capabilities,
        agent,
        respects_protections,
    }
}

async fn read(
    tx: &Transaction<'_>,
    name: &str,
    project: Uuid,
) -> Result<Option<EffectiveAgentDefinition>, CloseRefusal> {
    read_named_agent_definition_in(tx, name, Some(project))
        .await
        .map_err(|_| CloseRefusal::SnapshotUnavailable(UNREADABLE))
}

fn sha256<E>(text: &Result<String, E>) -> Result<String, CloseRefusal> {
    let text = text
        .as_ref()
        .map_err(|_| CloseRefusal::SnapshotUnavailable(UNREADABLE))?;
    Ok(Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// `get_variable_subset(session, ("_agent_type",))`: the stored value over the project's
/// enabled defaults; a stored key wins even when its value is null.
async fn agent_type(tx: &Transaction<'_>, session: Uuid) -> Result<Option<Value>, CloseRefusal> {
    let defaults = tx
        .query(
            "SELECT default_value FROM session_variable_defaults
             WHERE deleted_at IS NULL AND enabled = TRUE AND name = $2
               AND (project_id IS NULL
                    OR project_id = (SELECT project_id FROM sessions WHERE id = $1))
             ORDER BY project_id IS NOT NULL",
            &[&session, &AGENT_TYPE],
        )
        .await?;
    let mut role = match defaults.last() {
        Some(row) => Some(
            row.try_get::<_, Option<Value>>(0)
                .map_err(row_error)?
                .map_or(
                    Value::Null,
                    gobby_core::session_variables::decode_default_value,
                ),
        ),
        None => None,
    };
    let stored = tx
        .query_opt(
            "SELECT variables::text FROM session_variables WHERE session_id = $1",
            &[&session],
        )
        .await?
        .map(|row| row.try_get::<_, Option<String>>(0))
        .transpose()
        .map_err(row_error)?
        .flatten();
    if let Some(text) = stored
        && let Ok(Value::Object(mut fields)) = serde_json::from_str::<Value>(&text)
        && let Some(value) = fields.remove(AGENT_TYPE)
    {
        role = Some(value);
    }
    Ok(role)
}
