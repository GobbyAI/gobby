use gobby_agents::spawn_eligibility::{MAX_AGENT_DEPTH, depth_refusal};
use gobby_core::mcp::{LauncherScope, ToolCaller, ToolContext};
use gobby_core::postgres_pool::{RowError, Transaction, TransactionError};
use uuid::Uuid;

use crate::agent_spawn_facts::{ParentFacts, resolve_parent};
use crate::front_door::admission::agent::LIVE_SESSION_STATUSES;

use super::request::SpawnArgs;

pub(super) struct Actor {
    pub id: Uuid,
    pub project: Option<Uuid>,
    pub machine: Uuid,
    pub owner: Uuid,
    pub source: String,
    pub depth: Option<i32>,
    pub run: Option<Uuid>,
    pub agent: Option<String>,
}

pub(super) struct Authority {
    pub actor: Actor,
    pub parent: ParentFacts,
    pub parent_explicit: bool,
}

impl Authority {
    pub fn child_depth(&self) -> Result<i32, String> {
        self.parent.depth_check()?;
        if let Some(reason) = depth_refusal(self.actor.depth, MAX_AGENT_DEPTH) {
            return Err(reason);
        }
        let caller = self.actor.depth.unwrap_or(0);
        let parent = self.parent.depth.unwrap_or(0);
        Ok(caller.max(parent) + 1)
    }
}

pub(super) async fn resolve_authority(
    tx: &Transaction<'_>,
    ctx: &ToolContext,
    args: &SpawnArgs,
) -> Result<Result<Authority, String>, TransactionError> {
    let Some(principal) = &ctx.caller else {
        return Ok(Err("Verified spawn caller is required".into()));
    };
    let context_project = ctx.project_id.as_deref().and_then(parse_uuid);
    let context_id = ctx.session_id.as_deref().and_then(parse_uuid);
    let (claimed_session, claimed_project, claimed_run, user) = match principal {
        ToolCaller::Session {
            session_id,
            project_id,
            user_id,
        } => (
            parse_uuid(session_id),
            parse_uuid(project_id),
            None,
            user_id.as_deref().and_then(parse_uuid),
        ),
        ToolCaller::Agent {
            session_id,
            project_id,
            user_id,
            agent_run_id,
        } => (
            parse_uuid(session_id),
            parse_uuid(project_id),
            agent_run_id.as_deref().and_then(parse_uuid),
            user_id.as_deref().and_then(parse_uuid),
        ),
        ToolCaller::ApiKey { user_id } | ToolCaller::Browser { user_id } => {
            (context_id, context_project, None, parse_uuid(user_id))
        }
        ToolCaller::DaemonOwned {
            launcher:
                LauncherScope::Bound {
                    user_id,
                    run_fact: Some(run),
                },
        } => {
            if context_project != parse_uuid(run.project_id()) {
                return Ok(Err(
                    "Daemon execution and caller project identity disagree".into()
                ));
            }
            (
                context_id,
                context_project,
                None,
                user_id.as_deref().and_then(parse_uuid),
            )
        }
        ToolCaller::DaemonOwned { .. } => {
            return Ok(Err("Verified spawn caller session is required".into()));
        }
    };
    let Some(caller_id) = claimed_session else {
        return Ok(Err("Verified spawn caller session is required".into()));
    };
    if context_id.is_some_and(|id| id != caller_id) {
        return Ok(Err(
            "Request principal and caller session identity disagree".into(),
        ));
    }
    let Some(row) = tx
        .query_opt(
            "SELECT s.project_id, s.machine_id, m.owner_user_id, s.source, s.agent_depth,
                s.agent_run_id, r.agent_name, r.child_session_id, s.status, s.external_id
         FROM sessions s LEFT JOIN machines m ON m.id = s.machine_id
         LEFT JOIN agent_runs r ON r.id = s.agent_run_id WHERE s.id = $1",
            &[&caller_id],
        )
        .await?
    else {
        return Ok(Err("Verified spawn caller session was not found".into()));
    };
    let owner: Option<Uuid> = row.try_get(2).map_err(RowError::from)?;
    let Some(owner) = owner.filter(|owner| user == Some(*owner)) else {
        return Ok(Err("Caller does not own this session's machine".into()));
    };
    let status: String = row.try_get(8).map_err(RowError::from)?;
    if !LIVE_SESSION_STATUSES.contains(&status.as_str()) {
        return Ok(Err("Caller session is not live".into()));
    }
    if let ToolCaller::DaemonOwned { launcher } = principal {
        let external: String = row.try_get(9).map_err(RowError::from)?;
        if !launcher
            .run_fact()
            .is_some_and(|run| external.strip_prefix("pipeline-") == Some(run.run_id()))
        {
            return Ok(Err(
                "Daemon execution and caller session identity disagree".into()
            ));
        }
    }
    let actor = Actor {
        id: caller_id,
        project: row.try_get(0).map_err(RowError::from)?,
        machine: row.try_get(1).map_err(RowError::from)?,
        owner,
        source: row.try_get(3).map_err(RowError::from)?,
        depth: row.try_get(4).map_err(RowError::from)?,
        run: row.try_get(5).map_err(RowError::from)?,
        agent: row.try_get(6).map_err(RowError::from)?,
    };
    if claimed_project.is_some_and(|project| Some(project) != actor.project)
        || claimed_run.is_some_and(|run| Some(run) != actor.run)
        || ctx
            .machine_id
            .as_deref()
            .and_then(parse_uuid)
            .is_some_and(|machine| machine != actor.machine)
    {
        return Ok(Err(
            "Request principal and caller session identity disagree".into(),
        ));
    }
    let run_child: Option<Uuid> = row.try_get(7).map_err(RowError::from)?;
    match actor.run {
        Some(_) if run_child != Some(actor.id) || actor.agent.is_none() => {
            return Ok(Err(
                "Spawned caller has no matching agent run definition".into()
            ));
        }
        None if actor.depth != Some(0) => {
            return Ok(Err("Spawned caller has no recorded agent run".into()));
        }
        _ => {}
    }
    let actor_ref = actor.id.to_string();
    let parent_ref = args.parent_session_id.as_deref().unwrap_or(&actor_ref);
    let parent = match resolve_parent(tx, parent_ref, actor.project).await? {
        Ok(Some(parent)) => parent,
        _ => return Ok(Err("Reporting parent session was not found".into())),
    };
    let parent_row = tx
        .query_one(
            "SELECT s.status, m.owner_user_id FROM sessions s
         LEFT JOIN machines m ON m.id = s.machine_id WHERE s.id = $1",
            &[&parent.id],
        )
        .await?;
    let parent_owner: Option<Uuid> = parent_row.try_get(1).map_err(RowError::from)?;
    if parent_owner != Some(actor.owner) {
        return Ok(Err(
            "Caller does not own the reporting parent's machine".into()
        ));
    }
    let status: String = parent_row.try_get(0).map_err(RowError::from)?;
    if !LIVE_SESSION_STATUSES.contains(&status.as_str()) {
        return Ok(Err("Reporting parent session is not live".into()));
    }
    Ok(Ok(Authority {
        actor,
        parent,
        parent_explicit: args.parent_session_id.is_some(),
    }))
}

pub(super) fn parse_uuid(value: &str) -> Option<Uuid> {
    Uuid::parse_str(value).ok()
}
