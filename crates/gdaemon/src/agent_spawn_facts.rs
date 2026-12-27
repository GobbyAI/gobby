//! Read-only parent and project slot facts shared by spawn admission and preview.

use gobby_agents::spawn_eligibility::{ActiveSpawnCounts, MAX_AGENT_DEPTH, depth_refusal};
use gobby_core::config::exact_key_default;
use gobby_core::postgres_pool::{RowError, Transaction, TransactionError};
use gobby_sessions::refs::resolve_session_ref;
use serde_json::Value;
use uuid::Uuid;

pub(crate) struct ParentFacts {
    pub(crate) id: Uuid,
    pub(crate) project_id: Option<Uuid>,
    pub(crate) machine_id: Uuid,
    pub(crate) source: String,
    pub(crate) depth: Option<i32>,
}

impl ParentFacts {
    pub(crate) fn depth_check(&self) -> Result<&'static str, String> {
        depth_refusal(self.depth, MAX_AGENT_DEPTH).map_or(Ok("OK"), Err)
    }
}

pub(crate) async fn resolve_parent(
    tx: &Transaction<'_>,
    reference: &str,
    caller_project: Option<Uuid>,
) -> Result<Result<Option<ParentFacts>, String>, TransactionError> {
    let resolved = resolve_session_ref(tx, reference, caller_project).await?;
    let id = match resolved.or_python_error(reference, caller_project) {
        Ok(id) => id,
        Err(reason) => return Ok(Err(reason)),
    };
    let row = tx
        .query_opt(
            "SELECT project_id, machine_id, source, agent_depth FROM sessions WHERE id = $1",
            &[&id],
        )
        .await?;
    Ok(Ok(row
        .map(|row| {
            Ok::<_, RowError>(ParentFacts {
                id,
                project_id: row.try_get(0)?,
                machine_id: row.try_get(1)?,
                source: row.try_get(2)?,
                depth: row.try_get(3)?,
            })
        })
        .transpose()?))
}

pub(crate) async fn active_spawn_counts(
    tx: &Transaction<'_>,
    project: Uuid,
    parent: Uuid,
) -> Result<ActiveSpawnCounts, TransactionError> {
    let row = tx
        .query_one(
            "SELECT COUNT(*), COUNT(*) FILTER (WHERE r.parent_session_id = $2)
             FROM agent_runs r JOIN sessions s ON s.id = r.parent_session_id
             WHERE s.project_id = $1 AND r.status IN ('pending', 'running')",
            &[&project, &parent],
        )
        .await?;
    Ok(ActiveSpawnCounts {
        total: row.try_get(0).map_err(RowError::from)?,
        spawned_by_parent: row.try_get(1).map_err(RowError::from)?,
    })
}

pub(crate) async fn slot_cap(tx: &Transaction<'_>) -> Result<u32, TransactionError> {
    const KEY: &str = "max_active_agents";
    let row = tx
        .query_opt("SELECT value FROM config_store WHERE key = $1", &[&KEY])
        .await?;
    let stored = row
        .map(|row| row.try_get::<_, String>(0))
        .transpose()
        .map_err(RowError::from)?
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
    Ok(stored
        .as_ref()
        .unwrap_or_else(|| exact_key_default(KEY).unwrap_or(&Value::Null))
        .as_u64()
        .filter(|cap| (1..=1000).contains(cap))
        .map_or(20, |cap| cap as u32))
}
