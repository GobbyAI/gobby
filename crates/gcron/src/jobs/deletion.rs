use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Pool, Transaction};
use tokio::sync::watch;
use tokio_postgres::types::ToSql;
use uuid::Uuid;

use crate::output_files::{OutputFiles, remove_outputs};
use crate::runs::delete_history;
use crate::write::write;

use super::{forbidden, lock_job, storage_error};

/// The jobs a deletion names.
pub(super) enum Selection<'a> {
    /// One job of a project, unless the system manages it.
    Job { project_id: Uuid, id: Uuid },
    /// The jobs a locking query returns.
    Query(&'a str, &'a [&'a (dyn ToSql + Sync)]),
}

impl Selection<'_> {
    /// Locks the named jobs and returns those that exist, or refuses.
    async fn lock(&self, tx: &Transaction<'_>) -> Result<Vec<Uuid>, DomainError> {
        match *self {
            Self::Job { project_id, id } => match lock_job(tx, Some(project_id), id).await? {
                Some(job) if job.is_system => {
                    Err(forbidden("System-managed cron jobs cannot be deleted"))
                }
                job => Ok(job.map(|_| id).into_iter().collect()),
            },
            Self::Query(select, parameters) => tx
                .query(select, parameters)
                .await
                .map_err(storage_error)?
                .into_iter()
                .map(|row| row.try_get(0).map_err(storage_error))
                .collect(),
        }
    }
}

/// Deletes the selected jobs, all or none. Their finished runs go first, page by page, so that
/// the last write fits its time limit however long the history is: a deletion that ends early
/// keeps every job with a shorter history, and a repeat gets further.
pub(super) async fn delete_jobs(
    db: &Pool,
    selection: Selection<'_>,
    files: Option<&OutputFiles>,
    stop: Option<&watch::Sender<bool>>,
) -> Result<u64, DomainError> {
    // A refused deletion ends here and removes no history.
    let chosen = write(db, async |tx| selection.lock(tx).await).await?;
    if chosen.is_empty() {
        return Ok(0);
    }
    // The last write decides about runs that are still open, here or in a pipeline.
    let finished =
        "cron_job_id = ANY($1::uuid[]) AND status NOT IN ('pending', 'running', 'dispatched')";
    if !delete_history(db, files, finished, &chosen, stop).await? {
        return Ok(0);
    }
    let (deleted, runs) = write(db, async |tx| {
        let ids = selection.lock(tx).await?;
        if ids.is_empty() {
            return Ok((0, Vec::new()));
        }
        let runs = if files.is_some() {
            tx.query(
                "SELECT id FROM cron_runs WHERE cron_job_id = ANY($1::uuid[])",
                &[&ids],
            )
            .await
            .map_err(storage_error)?
            .into_iter()
            .map(|row| row.try_get(0).map_err(storage_error))
            .collect::<Result<Vec<Uuid>, _>>()?
        } else {
            Vec::new()
        };
        let deleted = tx
            .execute("DELETE FROM cron_jobs WHERE id = ANY($1::uuid[])", &[&ids])
            .await
            .map_err(storage_error)?;
        Ok((deleted, runs))
    })
    .await?;
    if let Some(files) = files {
        remove_outputs(files, runs).await;
    }
    Ok(deleted)
}
