use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Pool, Transaction};
use tokio_postgres::types::ToSql;
use uuid::Uuid;

use crate::output_files::{OutputFiles, remove_outputs};
use crate::write::write;

use super::storage_error;

pub(super) async fn delete_selected_jobs(
    db: &Pool,
    select: &str,
    parameters: &[&(dyn ToSql + Sync)],
    files: Option<&OutputFiles>,
) -> Result<u64, DomainError> {
    delete_locked_jobs(db, files, async |tx| {
        tx.query(select, parameters)
            .await
            .map_err(storage_error)?
            .into_iter()
            .map(|row| row.try_get(0).map_err(storage_error))
            .collect()
    })
    .await
}

pub(super) async fn delete_locked_jobs(
    db: &Pool,
    files: Option<&OutputFiles>,
    select: impl AsyncFnOnce(&Transaction<'_>) -> Result<Vec<Uuid>, DomainError>,
) -> Result<u64, DomainError> {
    let (deleted, runs) = write(db, async |tx| {
        let ids = select(tx).await?;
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
