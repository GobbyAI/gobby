//! Durable completion subscribers: sessions to notify when an execution or agent run ends.
//!
//! Mirrors `src/gobby/storage/pipeline_subscribers.py`. No method reads a project
//! scope, so one projectless store serves both Python classes.

use std::sync::Arc;

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::Pool;
use tokio_postgres::Row;
use tokio_postgres::types::ToSql;
use uuid::Uuid;

use super::{TxnError, column};

/// Agent run statuses that can still end.
const ACTIVE_AGENT_RUN_STATUSES: [&str; 3] = ["queued", "pending", "running"];
/// Agent run statuses that have ended.
const TERMINAL_AGENT_RUN_STATUSES: [&str; 4] = ["success", "error", "timeout", "cancelled"];

/// Whether a session subscribes to an agent run that can still end. A daemon-stop
/// cancelled original still counts until its resume metadata records a consuming
/// successor or an orphan reap request, start or finish (an empty string records
/// nothing). `$1` session, `$2` active statuses.
const ACTIVE_AGENT_WAIT: &str = "SELECT EXISTS (
        SELECT 1
        FROM completion_subscribers AS subscribers
        JOIN agent_runs AS ar ON ar.id = subscribers.completion_id
        WHERE subscribers.session_id = $1
          AND (
            ar.status = ANY($2::text[])
            OR (
              ar.status = 'cancelled'
              AND ar.terminal_reason = 'daemon_stop'
              AND (ar.resume_metadata_json #>> '{daemon_stop_resume_consumed_at}' IS NULL
                   OR ar.resume_metadata_json #>> '{daemon_stop_resume_consumed_at}' = '')
              AND (ar.resume_metadata_json #>> '{daemon_stop_orphan_reap_requested_at}' IS NULL
                   OR ar.resume_metadata_json #>> '{daemon_stop_orphan_reap_requested_at}' = '')
              AND (ar.resume_metadata_json #>> '{daemon_stop_orphan_reap_started_at}' IS NULL
                   OR ar.resume_metadata_json #>> '{daemon_stop_orphan_reap_started_at}' = '')
              AND (ar.resume_metadata_json #>> '{daemon_stop_orphan_reaped_at}' IS NULL
                   OR ar.resume_metadata_json #>> '{daemon_stop_orphan_reaped_at}' = '')
            )
          )
    ) AS has_active_agent_wait";

/// Completion subscriber storage across every project.
pub struct CompletionSubscriberStore {
    pool: Arc<Pool>,
}

impl CompletionSubscriberStore {
    pub fn new(pool: Arc<Pool>) -> Self {
        Self { pool }
    }

    /// Idempotent insert of one subscription.
    pub async fn add_completion_subscriber(
        &self,
        completion_id: Uuid,
        session_id: Uuid,
    ) -> Result<(), DomainError> {
        self.write_execute(
            "INSERT INTO completion_subscribers (completion_id, session_id)
             VALUES ($1, $2)
             ON CONFLICT (completion_id, session_id) DO NOTHING",
            &[&completion_id, &session_id],
        )
        .await?;
        Ok(())
    }

    /// Inserts each distinct session once; returns, in first-request order, the
    /// sessions whose rows this call created.
    pub async fn add_completion_subscribers(
        &self,
        completion_id: Uuid,
        session_ids: &[Uuid],
    ) -> Result<Vec<Uuid>, DomainError> {
        let mut unique: Vec<Uuid> = Vec::with_capacity(session_ids.len());
        for id in session_ids {
            if !unique.contains(id) {
                unique.push(*id);
            }
        }
        if unique.is_empty() {
            return Ok(unique);
        }
        let rows = self
            .pool
            .transaction(None, async |txn| {
                super::check_ambient_lease(&self.pool).map_err(TxnError)?;
                Ok::<_, TxnError>(
                    txn.query(
                        "INSERT INTO completion_subscribers (completion_id, session_id)
                         SELECT $1, session_id FROM unnest($2::uuid[]) AS session_id
                         ON CONFLICT (completion_id, session_id) DO NOTHING
                         RETURNING session_id",
                        &[&completion_id, &unique],
                    )
                    .await?,
                )
            })
            .await
            .map_err(|error: TxnError| error.0)?;
        let inserted = session_column(&rows)?;
        unique.retain(|id| inserted.contains(id));
        Ok(unique)
    }

    /// Subscribed sessions of one completion, in no guaranteed order.
    pub async fn get_completion_subscribers(
        &self,
        completion_id: Uuid,
    ) -> Result<Vec<Uuid>, DomainError> {
        let rows = self
            .read(
                "SELECT session_id FROM completion_subscribers WHERE completion_id = $1",
                &[&completion_id],
            )
            .await?;
        session_column(&rows)
    }

    /// Distinct completion ids that still have subscribers, ascending.
    pub async fn list_completion_ids(&self) -> Result<Vec<Uuid>, DomainError> {
        let rows = self
            .read(
                "SELECT DISTINCT completion_id FROM completion_subscribers ORDER BY completion_id",
                &[],
            )
            .await?;
        rows.iter()
            .map(|row| column(row, "completion_id"))
            .collect()
    }

    /// Whether the session subscribes to an agent run that can still end: an active run,
    /// or a daemon-stop cancelled original neither consumed nor fenced for reap.
    ///
    /// # Errors
    ///
    /// A failed read is `Unavailable` with Python's
    /// `PipelineSubscriberStorageError` message.
    pub async fn has_active_agent_wait(&self, session_id: Uuid) -> Result<bool, DomainError> {
        let unavailable = || {
            DomainError::new(
                DomainErrorClass::Unavailable,
                format!("Failed to query active agent wait for session {session_id}"),
            )
        };
        let active: &[&str] = &ACTIVE_AGENT_RUN_STATUSES;
        let client = self.pool.get().await.map_err(|_| unavailable())?;
        let row = client
            .query_opt(ACTIVE_AGENT_WAIT, &[&session_id, &active])
            .await
            .map_err(|_| unavailable())?;
        let Some(row) = row else {
            return Ok(false);
        };
        let waits: Option<bool> = row
            .try_get("has_active_agent_wait")
            .map_err(|_| unavailable())?;
        Ok(waits.unwrap_or(false))
    }

    /// Removes every subscriber of the completion, or only `session_ids` when given;
    /// an empty selection removes nothing.
    pub async fn remove_completion_subscribers(
        &self,
        completion_id: Uuid,
        session_ids: Option<&[Uuid]>,
    ) -> Result<(), DomainError> {
        match session_ids {
            Some([]) => {}
            Some(session_ids) => {
                self.write_execute(
                    "DELETE FROM completion_subscribers
                     WHERE completion_id = $1 AND session_id = ANY($2::uuid[])",
                    &[&completion_id, &session_ids],
                )
                .await?;
            }
            None => {
                self.write_execute(
                    "DELETE FROM completion_subscribers WHERE completion_id = $1",
                    &[&completion_id],
                )
                .await?;
            }
        }
        Ok(())
    }

    /// Removes subscriptions to terminal agent runs; returns the rows removed.
    pub async fn remove_completion_subscribers_for_terminal_agent_runs(
        &self,
    ) -> Result<u64, DomainError> {
        let terminal: &[&str] = &TERMINAL_AGENT_RUN_STATUSES;
        self.write_execute(
            "DELETE FROM completion_subscribers
             WHERE completion_id IN (
                 SELECT id FROM agent_runs WHERE status = ANY($1::text[])
             )",
            &[&terminal],
        )
        .await
    }

    async fn read(
        &self,
        statement: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<Row>, DomainError> {
        let client = self.pool.get().await.map_err(DomainError::internal)?;
        client
            .query(statement, params)
            .await
            .map_err(DomainError::internal)
    }

    async fn write_execute(
        &self,
        statement: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<u64, DomainError> {
        self.pool
            .transaction(None, async |txn| {
                super::check_ambient_lease(&self.pool).map_err(TxnError)?;
                Ok::<_, TxnError>(txn.execute(statement, params).await?)
            })
            .await
            .map_err(|error: TxnError| error.0)
    }
}

fn session_column(rows: &[Row]) -> Result<Vec<Uuid>, DomainError> {
    rows.iter().map(|row| column(row, "session_id")).collect()
}
