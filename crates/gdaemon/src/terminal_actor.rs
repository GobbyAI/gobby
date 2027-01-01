//! Which terminals a calling session may act on (`src/gobby/terminals/actor_scope.py`), for the
//! terminal tools and the workspace closes.

use gobby_core::postgres_pool::Pool;
use gobby_terminals::repository::Terminal;
use uuid::Uuid;

/// A session actor for terminal effects.
pub(crate) struct Actor {
    id: Uuid,
    pub(crate) project_id: Option<Uuid>,
}

/// Load the calling session; a missing or autonomous caller cannot act on terminals. A refusal
/// is its code and reason.
pub(crate) async fn actor(
    pool: &Pool,
    reference: &str,
) -> Result<Actor, (&'static str, String)> {
    let not_found = || {
        (
            "forbidden",
            format!("Caller session {reference} not found"),
        )
    };
    let Ok(id) = Uuid::parse_str(reference) else {
        return Err(not_found());
    };
    let row = async {
        let client = pool.get().await?;
        let row = client
            .query_opt(
                "SELECT project_id, agent_run_id IS NOT NULL FROM sessions WHERE id = $1",
                &[&id],
            )
            .await?;
        anyhow::Ok(match row {
            Some(row) => Some((row.try_get(0)?, row.try_get::<_, bool>(1)?)),
            None => None,
        })
    }
    .await;
    match row {
        Ok(Some((_, true))) => Err((
            "forbidden",
            "Autonomous agent sessions cannot act on terminals".into(),
        )),
        Ok(Some((project_id, false))) => Ok(Actor { id, project_id }),
        Ok(None) => Err(not_found()),
        // A failed read confirms nothing about the caller: refuse it as the service
        // being unavailable, never as an absent session.
        Err(_) => Err((
            "terminal_service_unavailable",
            "Daemon-tracked terminal service is unavailable".into(),
        )),
    }
}

/// actor_scope.py `admits`: the caller's project, the caller itself, or its agent tree. The error
/// is the reason of the refusal.
pub(crate) async fn admit(pool: &Pool, actor: &Actor, terminal: &Terminal) -> Result<(), String> {
    let admitted = actor.project_id == Some(terminal.project_id)
        || match terminal.session_id {
            Some(bound) => {
                bound == actor.id || related(pool, actor.id, bound).await.unwrap_or(false)
            }
            None => false,
        };
    if admitted {
        return Ok(());
    }
    Err(format!(
        "Terminal {} is outside the actor's project and agent tree",
        terminal.id
    ))
}

/// Whether either session is an ancestor of the other through `parent_session_id`.
pub(crate) async fn related(pool: &Pool, one: Uuid, other: Uuid) -> anyhow::Result<bool> {
    let client = pool.get().await?;
    // UNION drops repeated rows, so a parent_session_id cycle ends the walk.
    let row = client
        .query_one(
            "WITH RECURSIVE chain(origin, id) AS (
                 SELECT id, parent_session_id FROM sessions
                 WHERE id IN ($1, $2) AND parent_session_id IS NOT NULL
                 UNION
                 SELECT chain.origin, sessions.parent_session_id
                 FROM chain JOIN sessions ON sessions.id = chain.id
                 WHERE sessions.parent_session_id IS NOT NULL
             )
             SELECT EXISTS (SELECT 1 FROM chain
                 WHERE (origin = $1 AND id = $2) OR (origin = $2 AND id = $1))",
            &[&one, &other],
        )
        .await?;
    Ok(row.try_get::<_, bool>(0)?)
}
