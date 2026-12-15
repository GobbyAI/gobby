use gobby_core::domain_error::DomainError;
use tokio_postgres::{Client, Transaction, types::ToSql};
use uuid::Uuid;

use crate::output_files::{OutputFiles, collect_receipts, remove_receipts};

use super::storage_error;

pub(super) async fn delete_selected_jobs(
    db: &mut Client,
    select: &str,
    parameters: &[&(dyn ToSql + Sync)],
    files: Option<&OutputFiles>,
) -> Result<u64, DomainError> {
    let tx = db.transaction().await.map_err(storage_error)?;
    let ids = tx
        .query(select, parameters)
        .await
        .map_err(storage_error)?
        .into_iter()
        .map(|row| row.try_get(0).map_err(storage_error))
        .collect::<Result<Vec<Uuid>, _>>()?;
    delete_locked_jobs(tx, &ids, files).await
}

pub(super) async fn delete_locked_jobs(
    tx: Transaction<'_>,
    ids: &[Uuid],
    files: Option<&OutputFiles>,
) -> Result<u64, DomainError> {
    if ids.is_empty() {
        return Ok(0);
    }
    let receipts = if let Some(files) = files {
        let runs = tx
            .query(
                "SELECT id FROM cron_runs WHERE cron_job_id = ANY($1::uuid[])",
                &[&ids],
            )
            .await
            .map_err(storage_error)?
            .into_iter()
            .map(|row| row.try_get(0).map_err(storage_error))
            .collect::<Result<Vec<Uuid>, _>>()?;
        collect_receipts(files, runs).await?
    } else {
        Vec::new()
    };
    let deleted = tx
        .execute("DELETE FROM cron_jobs WHERE id = ANY($1::uuid[])", &[&ids])
        .await
        .map_err(storage_error)?;
    tx.commit().await.map_err(storage_error)?;
    if let Some(files) = files {
        remove_receipts(files, receipts).await;
    }
    Ok(deleted)
}
