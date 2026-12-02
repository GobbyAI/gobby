use gobby_core::domain_error::DomainError;
use tokio_postgres::Client;
use uuid::Uuid;

use crate::jobs::{Page, unimplemented_repository};
use crate::model::CronRun;

pub struct Runs;

impl Runs {
    pub async fn get(
        _db: &Client,
        _project_id: Uuid,
        _run_id: Uuid,
    ) -> Result<Option<CronRun>, DomainError> {
        Err(unimplemented_repository())
    }

    pub async fn list(
        _db: &Client,
        _project_id: Uuid,
        _job_id: Uuid,
        _limit: Option<u32>,
        _cursor: Option<&str>,
    ) -> Result<Page<CronRun>, DomainError> {
        Err(unimplemented_repository())
    }
}
