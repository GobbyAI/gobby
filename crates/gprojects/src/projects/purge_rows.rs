//! Hub rows owned by the dormant purge lifecycle.

use std::sync::Arc;

use gobby_core::embedding_generation::{EmbeddingGenerationState, ProjectionSourceKind};
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use uuid::Uuid;

use super::{DRAIN_TIMEOUT, NO_AUTHORITY, PurgeError, PurgeGrants};
use crate::projects::{protected_project_name, repository::archive_project};

pub(super) const ACTIVE_TERMINAL: PurgeError =
    PurgeError::Failed("Project still has active terminals");
// Match the existing projection ledger batch. Each transaction holds the
// shared ledger lock for at most this many changes.
const PROJECTION_BATCH: i64 = 100;

async fn lock_project(tx: &Transaction<'_>, project: Uuid) -> Result<bool, PurgeError> {
    let row = tx
        .query_opt(
            "SELECT name, deleted_at IS NOT NULL FROM projects WHERE id = $1 FOR NO KEY UPDATE",
            &[&project],
        )
        .await?
        .ok_or(PurgeError::NotFound)?;
    let name: String = row.try_get(0).map_err(TransactionError::from)?;
    if protected_project_name(&name) {
        return Err(PurgeError::Protected(name));
    }
    Ok(row.try_get(1).map_err(TransactionError::from)?)
}

pub(super) async fn archive(
    pool: &Pool,
    project: Uuid,
    grants: Option<&impl PurgeGrants>,
) -> Result<(), PurgeError> {
    pool.transaction(None, async |tx| {
        let archived = lock_project(tx, project).await?;
        let Some(grants) = grants else {
            return Err(NO_AUTHORITY);
        };
        if !grants.admits(tx, project).await? {
            return Err(NO_AUTHORITY);
        }
        if !archived {
            archive_project(tx, project).await?;
        }
        Ok(())
    })
    .await
}

pub(super) async fn guard_archived(tx: &Transaction<'_>, project: Uuid) -> Result<(), PurgeError> {
    // Both restore paths UPDATE this row. A no-key update lock excludes them
    // while still admitting terminal FK inserts until the final lock upgrade.
    if !lock_project(tx, project).await? {
        return Err(PurgeError::Failed("Project was restored during purge"));
    }
    if tx
        .query_opt(
            "SELECT 1 FROM terminals WHERE project_id = $1 AND state <> 'exited' LIMIT 1",
            &[&project],
        )
        .await?
        .is_some()
    {
        return Err(ACTIVE_TERMINAL);
    }
    Ok(())
}

pub(super) async fn has_active_terminals(pool: &Pool, project: Uuid) -> Result<bool, PurgeError> {
    Ok(pool
        .get()
        .await
        .map_err(|_| PurgeError::Database)?
        .query_opt(
            "SELECT 1 FROM terminals WHERE project_id = $1 AND state <> 'exited' LIMIT 1",
            &[&project],
        )
        .await
        .map_err(|_| PurgeError::Database)?
        .is_some())
}

pub(super) async fn memory_ids(pool: &Pool, project: Uuid) -> Result<Vec<String>, PurgeError> {
    pool.get()
        .await
        .map_err(|_| PurgeError::Database)?
        .query(
            "SELECT id::text FROM memories WHERE project_id = $1",
            &[&project],
        )
        .await
        .map_err(|_| PurgeError::Database)?
        .into_iter()
        .map(|row| {
            row.try_get(0)
                .map_err(TransactionError::from)
                .map_err(Into::into)
        })
        .collect()
}

pub(super) async fn delete_projection_rows(
    pool: &Arc<Pool>,
    project: Uuid,
) -> Result<(), PurgeError> {
    let ledger = EmbeddingGenerationState::new(Arc::clone(pool));
    // The outer transaction already holds shared daemon-write authority. If
    // an exclusive authority change queues ahead of a batch on the second
    // connection, bound the batch's lock wait so we can release the outer guard.
    let prelude = format!("SET LOCAL lock_timeout = '{}ms'", DRAIN_TIMEOUT.as_millis());
    for (kind, select, delete) in [
        (
            ProjectionSourceKind::Memory,
            "SELECT id FROM memories WHERE project_id = $1 ORDER BY id LIMIT $2 FOR UPDATE",
            "DELETE FROM memories WHERE id = ANY($1)",
        ),
        (
            ProjectionSourceKind::Tool,
            "SELECT tools.id FROM tools JOIN mcp_servers ON mcp_servers.id = tools.mcp_server_id
             WHERE mcp_servers.project_id = $1 ORDER BY tools.id LIMIT $2 FOR UPDATE OF tools",
            "DELETE FROM tools WHERE id = ANY($1)",
        ),
    ] {
        while pool
            .transaction_with_local(
                Some(&prelude),
                None,
                async |tx| -> Result<bool, PurgeError> {
                    let rows = tx.query(select, &[&project, &PROJECTION_BATCH]).await?;
                    if rows.is_empty() {
                        return Ok(false);
                    }
                    let ids = rows
                        .iter()
                        .map(|row| row.try_get::<_, Uuid>(0).map_err(TransactionError::from))
                        .collect::<Result<Vec<_>, _>>()?;
                    for id in &ids {
                        ledger
                            .append_change(tx, kind, &id.to_string(), true)
                            .await
                            .map_err(|_| PurgeError::Database)?;
                    }
                    tx.execute(delete, &[&ids]).await?;
                    Ok(true)
                },
            )
            .await?
        {}
    }
    Ok(())
}

pub(super) async fn delete_project_rows(
    tx: &Transaction<'_>,
    project: Uuid,
    grants: &impl PurgeGrants,
) -> Result<(), PurgeError> {
    // Upgrade the existing restore guard in this same transaction. The
    // separately committed projection batches never lock the parent.
    // The parent lock prevents new terminal/project-child inserts.
    // Lock exited rows too so a terminal cannot reopen after the check.
    tx.query_one(
        "SELECT id FROM projects WHERE id = $1 FOR UPDATE",
        &[&project],
    )
    .await?;
    // Data committed after cleanup ran would cascade without its drain or tombstone.
    // Ask the grant again under the parent lock, which blocks further child inserts.
    if !grants.admits(tx, project).await? {
        return Err(PurgeError::Failed(
            "Project gained data after purge cleanup",
        ));
    }
    for terminal in tx
        .query(
            "SELECT state FROM terminals WHERE project_id = $1 FOR UPDATE",
            &[&project],
        )
        .await?
    {
        if terminal
            .try_get::<_, &str>(0)
            .map_err(TransactionError::from)?
            != "exited"
        {
            return Err(ACTIVE_TERMINAL);
        }
    }

    // Lock existing tool parents and refuse if a late tool would be
    // cascaded without its ledger tombstone.
    tx.query(
        "SELECT id FROM mcp_servers WHERE project_id = $1 FOR UPDATE",
        &[&project],
    )
    .await?;
    if tx
        .query_opt(
            "SELECT 1 FROM tools JOIN mcp_servers ON mcp_servers.id = tools.mcp_server_id
                 WHERE mcp_servers.project_id = $1 LIMIT 1",
            &[&project],
        )
        .await?
        .is_some()
    {
        return Err(PurgeError::Failed("Project still has tool projection rows"));
    }

    for sql in [
        "UPDATE tasks SET parent_task_id = NULL WHERE project_id <> $1
             AND parent_task_id IN (SELECT id FROM tasks WHERE project_id = $1)",
        "UPDATE tasks SET created_in_session_id = NULL WHERE project_id <> $1
             AND created_in_session_id IN (SELECT id FROM sessions WHERE project_id = $1)",
        "UPDATE tasks SET closed_in_session_id = NULL WHERE project_id <> $1
             AND closed_in_session_id IN (SELECT id FROM sessions WHERE project_id = $1)",
        "UPDATE tasks SET claimed_by_session_id = NULL WHERE project_id <> $1
             AND claimed_by_session_id IN (SELECT id FROM sessions WHERE project_id = $1)",
        "UPDATE sessions SET parent_session_id = NULL WHERE project_id <> $1
             AND parent_session_id IN (SELECT id FROM sessions WHERE project_id = $1)",
        "DELETE FROM workflow_audit_log
             WHERE session_id IN (SELECT id FROM sessions WHERE project_id = $1)",
        "DELETE FROM agent_runs
             WHERE parent_session_id IN (SELECT id FROM sessions WHERE project_id = $1)",
        "UPDATE agent_runs SET child_session_id = NULL
             WHERE child_session_id IN (SELECT id FROM sessions WHERE project_id = $1)",
        "UPDATE agent_runs SET claimed_session_id = NULL
             WHERE claimed_session_id IN (SELECT id FROM sessions WHERE project_id = $1)",
        "UPDATE agent_runs SET terminal_id = NULL
             WHERE terminal_id IN (SELECT id FROM terminals WHERE project_id = $1)",
        "DELETE FROM terminals WHERE project_id = $1",
        "DELETE FROM tasks WHERE project_id = $1",
        "DELETE FROM plans WHERE project_id = $1",
        "DELETE FROM sessions WHERE project_id = $1",
        "DELETE FROM projects WHERE id = $1",
    ] {
        tx.execute(sql, &[&project]).await?;
    }
    Ok(())
}
