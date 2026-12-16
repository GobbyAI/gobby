use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use super::model::Error;

pub(super) async fn existing_default(
    _pool: &Pool,
    _local_machine: Uuid,
    _verified_project: Option<Uuid>,
) -> Result<Option<Uuid>, Error> {
    Err(Error::InvalidOp(
        "Workspace default lookup unavailable".into(),
    ))
}
