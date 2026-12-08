//! Transactional revision and notification shared by definition publishers.

use gobby_core::postgres_pool::{Transaction as PoolTransaction, TransactionError};
use tokio_postgres::{Error, Transaction};

pub(crate) const TOUCH_REVISION: &str = "WITH bumped AS (
    INSERT INTO definition_revisions (domain, revision) VALUES ($1, 1)
    ON CONFLICT (domain) DO UPDATE
        SET revision = definition_revisions.revision + 1, updated_at = NOW()
    RETURNING domain, revision
)
SELECT pg_notify('gobby_definition_revisions', domain || ':' || revision::text) FROM bumped";

pub(crate) async fn touch_revision(txn: &Transaction<'_>, domain: &str) -> Result<(), Error> {
    txn.execute(TOUCH_REVISION, &[&domain]).await?;
    Ok(())
}

/// Bump and notify a definition revision in the caller's pool transaction.
pub async fn touch_revision_in_pool(
    txn: &PoolTransaction<'_>,
    domain: &str,
) -> Result<(), TransactionError> {
    txn.execute(TOUCH_REVISION, &[&domain]).await?;
    Ok(())
}

pub(crate) fn database_error(error: &Error) -> String {
    error
        .as_db_error()
        .map_or_else(|| error.to_string(), |error| error.message().to_owned())
}
