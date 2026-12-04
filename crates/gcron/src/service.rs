use gobby_core::domain_error::DomainError;
use tokio_postgres::Client;
use uuid::Uuid;

use crate::model::CronJob;

pub async fn resolve_job(
    _db: &Client,
    _project: Uuid,
    _id_or_name: &str,
) -> Result<Option<CronJob>, DomainError> {
    Ok(None)
}
