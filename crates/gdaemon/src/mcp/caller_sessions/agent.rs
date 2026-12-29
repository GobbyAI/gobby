//! Session and run identity for an admitted REST bearer.

use gobby_core::admission::AgentClaims;
use gobby_core::capability_token::SESSION_TOKEN_KIND;
use gobby_core::postgres_pool::Pool;
use gobby_core::session_lineage::live_run_child;
use uuid::Uuid;

use crate::front_door::admission::agent::LIVE_SESSION_STATUSES;

pub(in crate::mcp) enum AgentResolutionError {
    Inactive,
    RunIdentity(&'static str),
    Unavailable,
}

/// Resolve only the signed session, or the signed run's live, mutually bound child.
/// A foreign or missing row gives the same refusal.
pub(in crate::mcp) async fn resolve_rest_agent(
    pool: &Pool,
    claims: &AgentClaims,
) -> Result<(Uuid, Uuid), AgentResolutionError> {
    use AgentResolutionError::{Inactive, RunIdentity, Unavailable};

    let (Ok(session), Ok(project), Ok(machine)) = (
        Uuid::parse_str(&claims.session_id),
        Uuid::parse_str(&claims.project_id),
        Uuid::parse_str(&claims.machine_id),
    ) else {
        return Err(Inactive);
    };
    if claims.kind != SESSION_TOKEN_KIND {
        let run = claims
            .agent_run_id
            .as_deref()
            .and_then(|id| Uuid::parse_str(id).ok())
            .ok_or(RunIdentity("Invalid agent run identity"))?;
        let child = live_run_child(pool, run, project, Some(machine))
            .await
            .map_err(|_| Unavailable)?
            .ok_or(RunIdentity("Invalid agent run identity"))?;
        return Ok((child, project));
    }

    let client = pool.get().await.map_err(|_| Unavailable)?;
    let row = client
        .query_opt(
            "SELECT EXISTS (
                 SELECT 1 FROM agent_runs
                 WHERE child_session_id = s.id AND status IN ('queued', 'pending', 'running')
             ) AS has_run
             FROM sessions s
             WHERE s.id = $1 AND s.project_id = $2 AND s.machine_id = $3
               AND s.status = ANY($4)",
            &[&session, &project, &machine, &&LIVE_SESSION_STATUSES[..]],
        )
        .await
        .map_err(|_| Unavailable)?
        .ok_or(Inactive)?;
    if row.try_get::<_, bool>("has_run").map_err(|_| Unavailable)? {
        return Err(RunIdentity("Missing agent run identity"));
    }
    Ok((session, project))
}
