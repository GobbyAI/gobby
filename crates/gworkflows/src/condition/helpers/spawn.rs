//! Spawn, messaging and operator authority (`condition_helpers_sessions.py:131-238,360-428,
//! 518-528`, `condition_helpers_spawn.py:16-173`, `agent_resolver.py:68-82,127-177`,
//! `agent_models.py:37-51,420-433`).
//!
//! Every unresolvable identity is an error, as Python raises, so a block condition fails
//! closed. Not ported: the team manager's resume of its own seat
//! (`_manager_resumes_own_seat`), which only admits more.

use std::collections::HashSet;

use gobby_core::admission::py_strip;
use gobby_core::capabilities::{capabilities_contain, holds_capability};
use serde_json::{Map, Value as Json};

use super::message_delivery::is_session_uuid;
use super::sessions::{HelperQueries, LaunchError, Reads, spawn_authority_session};
use crate::condition::HelperError;
use crate::condition::rule_queries::{
    DefinitionRecord, InvalidDefinition, SessionRecord, SessionRole,
};
use crate::condition::value::{Value, require_hashable, truthy};

/// Fallback hops walked past the requested agent (`condition_helpers_sessions.py:160`).
pub const FALLBACK_CHAIN_MAX_HOPS: usize = 5;
/// The capability that lets a caller pass an explicit spawn network profile.
pub const OVERRIDE_SPAWN_NETWORK: &str = "override_spawn_network";
const SPAWN_ANY_AGENT: &str = "*";
const DEFAULT_AGENT: &str = "default";

/// Why an authority helper raised.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpawnError {
    /// An identity, definition or argument Python refuses with an exception.
    Invalid,
    /// A fallback chain longer than [`FALLBACK_CHAIN_MAX_HOPS`].
    FallbackDepth,
    Read(HelperError),
}

impl From<HelperError> for SpawnError {
    fn from(error: HelperError) -> Self {
        Self::Read(error)
    }
}

impl From<SpawnError> for HelperError {
    fn from(error: SpawnError) -> Self {
        match error {
            SpawnError::Read(error) => error,
            SpawnError::Invalid | SpawnError::FallbackDepth => Self::Exception,
        }
    }
}

type Answer = Result<bool, SpawnError>;

fn nonempty(value: &Value) -> Option<&str> {
    match value {
        Value::Str(text) if !text.is_empty() => Some(text),
        _ => None,
    }
}

/// `is_operator_session`: an unspawned, unseated terminal.
fn is_operator(session: &SessionRecord, role: Option<&Json>) -> bool {
    session.agent_run_id.as_deref().is_none_or(str::is_empty)
        && session.agent_depth == 0
        && match role {
            None | Some(Json::Null) => true,
            Some(Json::String(role)) => role == DEFAULT_AGENT,
            Some(_) => false,
        }
}

/// `operator_session(caller_id)`.
pub async fn operator_session(
    reads: &mut Reads<'_, impl HelperQueries + ?Sized>,
    caller: &Value,
) -> Answer {
    let Some(caller) = nonempty(caller).filter(|caller| is_session_uuid(caller)) else {
        return Ok(false);
    };
    let Some(session) = reads.session(caller, None).await? else {
        return Ok(false);
    };
    let role = match reads.role(caller).await? {
        SessionRole::Unavailable => None,
        SessionRole::Admitted(role) => role,
    };
    Ok(is_operator(&session, role.as_ref()))
}

/// `session_has_capability_or_operator`.
async fn capability_or_operator(
    reads: &mut Reads<'_, impl HelperQueries + ?Sized>,
    session_id: &str,
    capability: &str,
) -> Answer {
    let Some(session) = reads.session(session_id, None).await? else {
        return Ok(false);
    };
    let role = match reads.role(session_id).await? {
        SessionRole::Unavailable => None,
        SessionRole::Admitted(role) => role,
    };
    if is_operator(&session, role.as_ref()) {
        return Ok(true);
    }
    Ok(reads
        .definition(session_id)
        .await?
        .is_some_and(|definition| holds_capability(&definition.capabilities, capability)))
}

/// `_spawn_caller`: the verified caller and its run's definition name, `None` for a root.
pub async fn spawn_caller(
    reads: &mut Reads<'_, impl HelperQueries + ?Sized>,
    caller: &Value,
) -> Result<(SessionRecord, Option<String>), SpawnError> {
    let reference = nonempty(caller).ok_or(SpawnError::Invalid)?;
    let session = reads
        .session(reference, None)
        .await?
        .ok_or(SpawnError::Invalid)?;
    let Some(run_id) = session.agent_run_id.clone() else {
        return if session.agent_depth == 0 {
            Ok((session, None))
        } else {
            Err(SpawnError::Invalid)
        };
    };
    let run = reads
        .queries()
        .agent_run(&run_id)
        .await?
        .ok_or(SpawnError::Invalid)?;
    let name = run
        .agent_name
        .filter(|name| !name.is_empty())
        .ok_or(SpawnError::Invalid)?;
    if run.child_session_id.as_deref() != Some(session.id.as_str()) {
        return Err(SpawnError::Invalid);
    }
    Ok((session, Some(name)))
}

/// `resolve_agent_with_row`: a terminal backend raises; an invalid body reads as no row.
async fn resolve_with_row(
    reads: &mut Reads<'_, impl HelperQueries + ?Sized>,
    name: &str,
    project_id: Option<&str>,
) -> Result<Option<DefinitionRecord>, SpawnError> {
    match reads.named_definition(name, project_id).await? {
        Some(Ok(row)) if row.terminal_backend => Err(SpawnError::Invalid),
        Some(Err(InvalidDefinition {
            terminal_backend: true,
        })) => Err(SpawnError::Invalid),
        Some(Ok(row)) => Ok(Some(row)),
        Some(Err(_)) | None => Ok(None),
    }
}

/// The body `resolve_agent` gives an unstored `default` (`agent_resolver.py:166-176`).
fn builtin_default() -> DefinitionRecord {
    DefinitionRecord {
        name: DEFAULT_AGENT.to_owned(),
        enabled: true,
        send_message_targets: vec!["parent".to_owned()],
        ..DefinitionRecord::default()
    }
}

/// `resolve_agent`.
async fn resolve_agent(
    reads: &mut Reads<'_, impl HelperQueries + ?Sized>,
    name: &str,
    project_id: Option<&str>,
) -> Result<Option<DefinitionRecord>, SpawnError> {
    Ok(match resolve_with_row(reads, name, project_id).await? {
        Some(row) => Some(row),
        None => (name == DEFAULT_AGENT).then(builtin_default),
    })
}

/// `_resolve_hop`: the hop's body and whether its row is enabled.
async fn resolve_hop(
    reads: &mut Reads<'_, impl HelperQueries + ?Sized>,
    target: &str,
    project_id: Option<&str>,
) -> Result<Option<(DefinitionRecord, bool)>, SpawnError> {
    if let Some(row) = resolve_with_row(reads, target, project_id).await? {
        let enabled = row.enabled;
        return Ok(Some((row, enabled)));
    }
    Ok(resolve_agent(reads, target, project_id)
        .await?
        .map(|body| (body, true)))
}

/// `AgentDefinitionBody.may_spawn`; a non-string agent equals no listed name.
fn may_spawn(body: &DefinitionRecord, agent: &Value) -> bool {
    body.spawnable_agents == [SPAWN_ANY_AGENT]
        || matches!(agent, Value::Str(name) if body.spawnable_agents.iter().any(|listed| **listed == **name))
}

/// `AgentDefinitionBody.admits_spawner`.
fn admits_spawner(body: &DefinitionRecord, capabilities: &[String]) -> bool {
    body.spawner_capabilities.is_empty()
        || body
            .spawner_capabilities
            .iter()
            .any(|required| holds_capability(capabilities, required))
}

/// `_fallback_chain`: `target` and every fallback spawn_agent may start in its place.
async fn fallback_chain(
    reads: &mut Reads<'_, impl HelperQueries + ?Sized>,
    target: &str,
    project_id: Option<&str>,
) -> Result<Vec<String>, SpawnError> {
    let mut chain = vec![target.to_owned()];
    let mut body = resolve_agent(reads, target, project_id).await?;
    for _ in 0..FALLBACK_CHAIN_MAX_HOPS {
        let Some(candidate) = next_fallback(body.as_ref(), &chain) else {
            break;
        };
        body = resolve_agent(reads, &candidate, project_id).await?;
        if body.is_none() {
            break;
        }
        chain.push(candidate);
    }
    if next_fallback(body.as_ref(), &chain).is_some() {
        return Err(SpawnError::FallbackDepth);
    }
    Ok(chain)
}

fn next_fallback(body: Option<&DefinitionRecord>, chain: &[String]) -> Option<String> {
    body.and_then(|body| body.fallback_agent.clone())
        .filter(|candidate| !candidate.is_empty() && !chain.contains(candidate))
}

/// `spawn_target_allowed(caller_ref, tool_name, agent, ...)`. `target_project_id` is the
/// launch's project, which admission passes and a rule condition cannot.
pub async fn spawn_target_allowed(
    reads: &mut Reads<'_, impl HelperQueries + ?Sized>,
    caller: &Value,
    tool_name: &Value,
    agent: &Value,
    target_project_id: Option<&str>,
) -> Answer {
    let reference = match caller {
        Value::Str(text) => Some(&**text),
        _ => None,
    };
    let authority =
        spawn_authority_session(reads, reference)
            .await
            .map_err(|error| match error {
                LaunchError::Read(error) => SpawnError::Read(error),
                _ => SpawnError::Invalid,
            })?;
    let authority = Value::Str(authority.into());
    let (session, name) = spawn_caller(reads, &authority).await?;
    let name = match name {
        Some(name) => name,
        None => {
            if operator_session(reads, &authority).await? {
                return Ok(true);
            }
            let Some(stored) = reads.definition(&session.id).await? else {
                return Ok(false);
            };
            if let Some(project_id) = &session.project_id {
                reads.seed_named_definition(&stored, project_id);
            }
            stored.name
        }
    };
    if !matches!(tool_name, Value::Str(tool) if &**tool == "spawn_agent") {
        return Err(SpawnError::Invalid);
    }
    let body = resolve_agent(reads, &name, session.project_id.as_deref())
        .await?
        .ok_or(SpawnError::Invalid)?;
    let target = if truthy(agent) {
        agent.clone()
    } else {
        Value::Str(DEFAULT_AGENT.into())
    };
    let Some(project_id) = target_project_id else {
        return Ok(may_spawn(&body, &target));
    };
    let Value::Str(target) = &target else {
        return Err(SpawnError::Invalid);
    };
    let chain = fallback_chain(reads, target, Some(project_id)).await?;
    Ok(chain
        .into_iter()
        .all(|name| may_spawn(&body, &Value::Str(name.into()))))
}

/// `network_override_allowed(caller_ref)`.
pub async fn network_override_allowed(
    reads: &mut Reads<'_, impl HelperQueries + ?Sized>,
    caller: &Value,
) -> Answer {
    let (session, name) = spawn_caller(reads, caller).await?;
    let Some(name) = name else {
        return capability_or_operator(reads, &session.id, OVERRIDE_SPAWN_NETWORK).await;
    };
    Ok(
        resolve_with_row(reads, &name, session.project_id.as_deref())
            .await?
            .is_some_and(|row| {
                row.enabled && holds_capability(&row.capabilities, OVERRIDE_SPAWN_NETWORK)
            }),
    )
}

/// `send_message_target_allowed(caller_ref, agent_type, target)`.
pub async fn send_message_target_allowed(
    reads: &mut Reads<'_, impl HelperQueries + ?Sized>,
    caller: &Value,
    agent_type: &Value,
    target: &Value,
) -> Answer {
    let reference = nonempty(caller).ok_or(SpawnError::Invalid)?;
    let session = reads
        .session(reference, None)
        .await?
        .ok_or(SpawnError::Invalid)?;
    if session.agent_run_id.as_deref().is_none_or(str::is_empty) && session.agent_depth == 0 {
        return Ok(true);
    }
    let agent_type = nonempty(agent_type).ok_or(SpawnError::Invalid)?;
    // `get_by_name` and `model_validate`: no terminal-backend check, an invalid body raises.
    let body = match reads
        .named_definition(agent_type, session.project_id.as_deref())
        .await?
    {
        Some(Ok(body)) => body,
        Some(Err(_)) | None => return Err(SpawnError::Invalid),
    };
    let mode = if truthy(target) {
        target
    } else {
        &Value::Str("parent".into())
    };
    Ok(
        matches!(mode, Value::Str(mode) if body.send_message_targets.iter().any(|listed| **listed == **mode)),
    )
}

/// `_context_project_id`.
fn context_project_id(context: &Map<String, Json>) -> Option<String> {
    ["id", "project_id"].iter().find_map(|key| {
        context
            .get(*key)
            .and_then(Json::as_str)
            .map(py_strip)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    })
}

/// `_target_project_id`: the launch's project from its path, its parent, or the caller.
async fn target_project_id(
    reads: &mut Reads<'_, impl HelperQueries + ?Sized>,
    project_path: &Value,
    parent: &Value,
    caller_project: Option<&str>,
) -> Result<Option<String>, SpawnError> {
    let path = match project_path {
        Value::None => None,
        Value::Str(path) if py_strip(path).is_empty() => None,
        Value::Str(path) => Some(py_strip(path)),
        _ => return Err(SpawnError::Invalid),
    };
    let parent = match parent {
        Value::Str(parent) if parent.is_empty() => &Value::None,
        other => other,
    };
    if let Some(path) = path
        && let Some(context) = reads.queries().project_context(path).await?
    {
        return Ok(context_project_id(&context));
    }
    match parent {
        Value::None => {}
        Value::Str(parent) => {
            let parent = reads
                .session(parent, None)
                .await?
                .ok_or(SpawnError::Invalid)?;
            return Ok(parent.project_id);
        }
        _ => return Err(SpawnError::Invalid),
    }
    Ok(if path.is_some() {
        None
    } else {
        caller_project.map(str::to_owned)
    })
}

/// The launch target a capability helper walks: `"default"` for `None`, else the agent when it
/// is a non-empty string.
fn launch_target(agent: &Value) -> Option<String> {
    match agent {
        Value::None => Some(DEFAULT_AGENT.to_owned()),
        Value::Str(name) if !name.is_empty() => Some(name.to_string()),
        _ => None,
    }
}

/// `spawn_capabilities_allowed(caller_id, agent, project_path, parent_session_id,
/// authority_capability)`.
pub async fn spawn_capabilities_allowed(
    reads: &mut Reads<'_, impl HelperQueries + ?Sized>,
    caller: &Value,
    agent: &Value,
    project_path: &Value,
    parent: &Value,
    authority_capability: &Value,
) -> Answer {
    let (session, _) = spawn_caller(reads, caller).await?;
    let Some(resolved) = reads.definition(&session.id).await? else {
        return Ok(false);
    };
    let Some(project_id) =
        target_project_id(reads, project_path, parent, session.project_id.as_deref()).await?
    else {
        return Ok(false);
    };
    let Some(mut target) = launch_target(agent) else {
        return Ok(false);
    };
    let capabilities = &resolved.capabilities;
    // Python skips membership only for None; every other value must be hashable.
    let launch_authority = match authority_capability {
        Value::None => false,
        Value::Str(capability) => capabilities.iter().any(|held| **held == **capability),
        other => {
            require_hashable(other).map_err(|_| SpawnError::Invalid)?;
            false
        }
    };
    let scope = &resolved.spawnable_agents;
    let compare =
        (scope.is_empty() || scope.iter().any(|name| name == SPAWN_ANY_AGENT)) && !launch_authority;
    let mut visited = HashSet::new();
    for _ in 0..=FALLBACK_CHAIN_MAX_HOPS {
        if launch_authority && target == DEFAULT_AGENT {
            return Ok(false);
        }
        if !visited.insert(target.clone()) {
            return Ok(true);
        }
        let Some((body, true)) = resolve_hop(reads, &target, Some(&project_id)).await? else {
            return Ok(false);
        };
        if !admits_spawner(&body, capabilities)
            || compare && !capabilities_contain(capabilities, &body.capabilities)
        {
            return Ok(false);
        }
        match body.fallback_agent.filter(|next| !next.is_empty()) {
            Some(next) => target = next,
            None => return Ok(true),
        }
    }
    Ok(false)
}

/// `spawner_admitted(caller_id, agent, project_path, parent_session_id)`.
pub async fn spawner_admitted(
    reads: &mut Reads<'_, impl HelperQueries + ?Sized>,
    caller: &Value,
    agent: &Value,
    project_path: &Value,
    parent: &Value,
) -> Answer {
    let (session, _) = spawn_caller(reads, caller).await?;
    let capabilities = reads
        .definition(&session.id)
        .await?
        .map(|definition| definition.capabilities)
        .unwrap_or_default();
    let project_id =
        target_project_id(reads, project_path, parent, session.project_id.as_deref()).await?;
    let Some(mut target) = launch_target(agent) else {
        return Ok(true);
    };
    let mut visited = HashSet::new();
    for _ in 0..=FALLBACK_CHAIN_MAX_HOPS {
        if !visited.insert(target.clone()) {
            return Ok(true);
        }
        let Some((body, _)) = resolve_hop(reads, &target, project_id.as_deref()).await? else {
            return Ok(true);
        };
        if !admits_spawner(&body, &capabilities) {
            return Ok(false);
        }
        match body.fallback_agent.filter(|next| !next.is_empty()) {
            Some(next) => target = next,
            None => return Ok(true),
        }
    }
    Ok(false)
}
