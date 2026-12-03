//! Transactional revision and notification shared by definition publishers.

use tokio_postgres::{Error, Transaction};

pub(crate) async fn touch_revision(txn: &Transaction<'_>, domain: &str) -> Result<(), Error> {
    let row = txn
        .query_one(
            "INSERT INTO definition_revisions (domain, revision) VALUES ($1, 1)
             ON CONFLICT (domain) DO UPDATE
                 SET revision = definition_revisions.revision + 1, updated_at = NOW()
             RETURNING revision",
            &[&domain],
        )
        .await?;
    let revision: i64 = row.get(0);
    txn.execute(
        "SELECT pg_notify('gobby_definition_revisions', $1)",
        &[&format!("{domain}:{revision}")],
    )
    .await?;
    Ok(())
}

pub(crate) fn database_error(error: &Error) -> String {
    error
        .as_db_error()
        .map_or_else(|| error.to_string(), |error| error.message().to_owned())
}
