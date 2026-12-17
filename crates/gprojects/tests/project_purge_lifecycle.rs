//! The restore statement used by either runtime must contend with purge.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::http::StatusCode;
use gobby_core::postgres_pool::{Transaction, TransactionError};
use gobby_projects::projects::purge::{PurgeCleanup, PurgeGrants, PurgeLease, PurgeOutcome, purge};
use tokio::sync::Notify;
use uuid::Uuid;

use super::attachment_upload::{PROJECT, database};

#[derive(Default)]
struct PausedCleanup {
    entered: Notify,
    resume: Notify,
}

impl PurgeCleanup for PausedCleanup {
    async fn prepare(&self, _: Uuid) -> Result<(), &'static str> {
        Ok(())
    }

    async fn drain_project_jobs(&self, _: Uuid, _: Duration) -> Result<(), &'static str> {
        Ok(())
    }

    async fn clear_vectors(&self, _: Uuid, _: &[String]) -> Result<(), &'static str> {
        self.entered.notify_one();
        self.resume.notified().await;
        Ok(())
    }

    async fn clear_graph(&self, _: Uuid) -> Result<(), &'static str> {
        Ok(())
    }
}

struct Lease;

impl PurgeGrants for PausedCleanup {
    type Lease = Lease;

    async fn admits(&self, _: &Transaction<'_>, _: Uuid) -> Result<bool, TransactionError> {
        Ok(true)
    }

    async fn issue(&self, _: Uuid) -> Result<Self::Lease, &'static str> {
        Ok(Lease)
    }
}

impl PurgeLease for Lease {
    async fn invalidate_code(&self) -> Result<(), &'static str> {
        Ok(())
    }

    async fn revoke(self) -> Result<(), &'static str> {
        Ok(())
    }
}

/// Admits at archive time and refuses when asked again under the final parent lock, as a grant
/// does once a child row is committed after cleanup.
#[derive(Default)]
struct LateRefusal {
    asked: AtomicUsize,
}

impl PurgeCleanup for LateRefusal {
    async fn prepare(&self, _: Uuid) -> Result<(), &'static str> {
        Ok(())
    }

    async fn drain_project_jobs(&self, _: Uuid, _: Duration) -> Result<(), &'static str> {
        Ok(())
    }

    async fn clear_vectors(&self, _: Uuid, _: &[String]) -> Result<(), &'static str> {
        Ok(())
    }

    async fn clear_graph(&self, _: Uuid) -> Result<(), &'static str> {
        Ok(())
    }
}

impl PurgeGrants for LateRefusal {
    type Lease = Lease;

    async fn admits(&self, _: &Transaction<'_>, _: Uuid) -> Result<bool, TransactionError> {
        Ok(self.asked.fetch_add(1, Ordering::SeqCst) == 0)
    }

    async fn issue(&self, _: Uuid) -> Result<Self::Lease, &'static str> {
        Ok(Lease)
    }
}

#[tokio::test]
async fn final_refusal_keeps_the_archived_row() {
    let Some((_database, pool)) = database().await else {
        return;
    };
    let ports = LateRefusal::default();
    let outcome = purge(&pool, PROJECT, &ports, Some(&ports)).await;

    assert_eq!(
        PurgeOutcome::response(Some(outcome)).status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(ports.asked.load(Ordering::SeqCst), 2);
    let archived = pool
        .get()
        .await
        .unwrap()
        .query_one(
            "SELECT deleted_at IS NOT NULL FROM projects WHERE id = $1",
            &[&PROJECT.parse::<Uuid>().unwrap()],
        )
        .await
        .unwrap()
        .get::<_, bool>(0);
    assert!(archived, "refusal must leave the archived project in place");
}

#[tokio::test]
async fn restore_waits_while_purge_owns_the_archived_row() {
    let Some((_database, pool)) = database().await else {
        return;
    };
    let project = PROJECT.parse::<Uuid>().unwrap();
    pool.get()
        .await
        .unwrap()
        .execute(
            "INSERT INTO memories (id, project_id, content) VALUES ($1, $2, 'purge fixture')",
            &[&Uuid::new_v4(), &project],
        )
        .await
        .unwrap();

    let ports = Arc::new(PausedCleanup::default());
    let task = tokio::spawn({
        let pool = Arc::clone(&pool);
        let ports = Arc::clone(&ports);
        async move { purge(&pool, PROJECT, ports.as_ref(), Some(ports.as_ref())).await }
    });
    tokio::time::timeout(Duration::from_secs(10), ports.entered.notified())
        .await
        .expect("purge should reach projection cleanup");

    const RESTORE: &str = "UPDATE projects SET deleted_at = NULL, updated_at = now() WHERE id = $1";
    let restore: Result<u64, TransactionError> = pool
        .transaction_with_local(Some("SET LOCAL lock_timeout = '250ms'"), None, async |tx| {
            tx.execute(RESTORE, &[&project]).await
        })
        .await;
    ports.resume.notify_one();
    let outcome = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("purge must finish with its second connection slot")
        .unwrap();

    let Err(TransactionError::Server(blocked)) = restore else {
        panic!("restore must reach the hub and wait on the project row: {restore:?}");
    };
    assert_eq!(blocked.code().map(|state| state.code()), Some("55P03"));
    assert_eq!(
        PurgeOutcome::response(Some(outcome)).status(),
        StatusCode::OK
    );

    let connection = pool.get().await.unwrap();
    assert_eq!(connection.execute(RESTORE, &[&project]).await.unwrap(), 0);
    assert_eq!(
        connection
            .query_one(
                "SELECT count(*) FROM embedding_projection_changes WHERE source_kind = 'memory' AND is_tombstone",
                &[],
            )
            .await
            .unwrap()
            .get::<_, i64>(0),
        1
    );
}
