//! Expiration of soft-deleted definition rows on the hub.

use gobby_core::postgres_pool::{Pool, TransactionError};

use crate::sync::revisions::TOUCH_REVISION;

const PURGES: [(&str, &str); 4] = [
    ("rules", "rule_definitions"),
    ("agents", "agent_definitions"),
    ("variables", "session_variable_defaults"),
    ("pipelines", "pipeline_definitions"),
];

const EXPIRED: &str = "deleted_at < NOW() - INTERVAL '30 days'";

/// Purges one kind per transaction on the supplied lease-fenced pool. A failed
/// kind is reported before attempting the next kind, as in the worker step. After a
/// lost lease no further kind is attempted.
pub async fn purge_expired(pool: &Pool, mut on_error: impl FnMut(&'static str, TransactionError)) {
    for (domain, table) in PURGES {
        let result = pool
            .transaction(None, async |txn| {
                let delete = format!("DELETE FROM {table} WHERE {EXPIRED}");
                let (changed, children) = if domain == "agents" {
                    // Match only children of the rows this statement actually removes.
                    // The foreign key deletes those children with their parent.
                    let sql = format!(
                        "WITH purged AS ({delete} RETURNING id)
                         SELECT EXISTS (SELECT 1 FROM purged), EXISTS (
                             SELECT 1 FROM agent_step_workflows AS w
                             JOIN purged AS p ON p.id = w.agent_definition_id
                         )"
                    );
                    let row = txn.query_one(&sql, &[]).await?;
                    (row.get(0), row.get(1))
                } else {
                    (txn.execute(&delete, &[]).await? > 0, false)
                };
                if changed {
                    txn.execute(TOUCH_REVISION, &[&domain]).await?;
                }
                if children {
                    txn.execute(TOUCH_REVISION, &[&"agent_step_workflows"])
                        .await?;
                }
                Ok(())
            })
            .await;
        if let Err(error) = result {
            let lost = matches!(error, TransactionError::Stale(_));
            on_error(domain, error);
            if lost {
                break;
            }
        }
    }
}
