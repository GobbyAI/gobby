//! A refresh publishes only under the lease it was built with.

use std::cell::Cell;
use std::future::pending;
use std::time::Duration;

use anyhow::Result;
use axum::http::StatusCode;
use gobby_ai::providers::capabilities::coverage::AuditFailure;
use gobby_core::postgres_pool::PoolSettings;
use gobby_core::route_family::BoxFut;
use gobby_test_support::database::RunDatabase;
use serde_json::json;
use tokio::sync::watch;

use super::super::provider_capabilities::tests::migrated_database;
use super::*;

const DEPLOYMENT: &str = "metadata-step-fixture";
const LEASE_LOST: &str = "model metadata lease was lost";

struct NoAudit;

impl CoverageAudit for NoAudit {
    fn audit(&self) -> BoxFut<'_, Result<(), AuditFailure>> {
        Box::pin(async { Ok(()) })
    }
}

/// The step under an admitted lease, after one refresh that published the model `first`.
struct Lease {
    _database: RunDatabase,
    pool: Arc<Pool>,
    step: Refresh,
}

impl Lease {
    async fn refreshed() -> Result<Self> {
        let database = tokio::task::spawn_blocking(migrated_database).await??;
        let pool = Arc::new(Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-metadata-step-test".into(),
                acquire_timeout: Duration::from_secs(10),
            },
        )?);
        pool.get()
            .await?
            .execute(
                "INSERT INTO deployment_runtime \
                 (deployment_token, fencing_epoch, grant_signing_secret) \
                 VALUES ($1, 1, 'synthetic')",
                &[&DEPLOYMENT],
            )
            .await?;
        let fence = WriteFence::new(DEPLOYMENT, 1);
        pool.rebind_fence(fence.clone());
        let step = bind(Arc::clone(&pool), &fence, Arc::new(NoAudit))?;
        let lease = Self {
            _database: database,
            pool,
            step,
        };
        let first = lease.run(async |_| Ok(catalog("first"))).await;
        assert_eq!(first, (true, None), "the valid lease refreshes");
        assert_eq!(lease.models().await?, ["first"]);
        Ok(lease)
    }

    /// Runs the step once: whether it was ok, and its error.
    async fn run(
        &self,
        send: impl AsyncFnOnce(HostRequest) -> Result<HostResponse, TransportError>,
    ) -> (bool, Option<String>) {
        // The sender outlives the run: a dropped one reads as a stop.
        let (_running, stop) = watch::channel(false);
        let outcome = self.step.clone().attempt(NativeStop(stop), send).await;
        (outcome.ok, outcome.error)
    }

    async fn rotate_epoch(&self) -> Result<()> {
        self.pool
            .get()
            .await?
            .execute(
                "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = $1",
                &[&DEPLOYMENT],
            )
            .await?;
        Ok(())
    }

    async fn models(&self) -> Result<Vec<String>> {
        Ok(self
            .pool
            .get()
            .await?
            .query("SELECT model FROM model_metadata ORDER BY model", &[])
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect())
    }
}

/// The registry's answer naming one model.
fn catalog(model: &str) -> HostResponse {
    let body = json!({"data": [{"id": model, "context_length": 1000}]});
    HostResponse {
        status: StatusCode::OK,
        headers: Default::default(),
        body: body.to_string().into(),
    }
}

#[tokio::test]
async fn a_revoked_lease_sends_no_request_and_keeps_the_rows() -> Result<()> {
    let lease = Lease::refreshed().await?;
    lease.pool.revoke_fence();

    let requests = Cell::new(0);
    let outcome = lease
        .run(async |_| {
            requests.set(requests.get() + 1);
            Ok(catalog("second"))
        })
        .await;

    assert_eq!(
        (outcome, requests.get(), lease.models().await?),
        (
            (false, Some(LEASE_LOST.to_owned())),
            0,
            vec!["first".to_owned()]
        )
    );
    Ok(())
}

#[tokio::test]
async fn an_epoch_rotated_after_the_fetch_keeps_the_rows() -> Result<()> {
    let lease = Lease::refreshed().await?;

    let outcome = lease
        .run(async |_| {
            lease.rotate_epoch().await.expect("rotate the epoch");
            Ok(catalog("second"))
        })
        .await;

    assert_eq!(
        (outcome, lease.models().await?),
        (
            (false, Some(LEASE_LOST.to_owned())),
            vec!["first".to_owned()]
        )
    );
    Ok(())
}

#[tokio::test]
async fn stopping_a_refresh_does_not_report_completion() {
    let (stop, receiver) = watch::channel(false);
    let result = run_refresh(NativeStop(receiver.clone()), async {
        stop.send(true).unwrap();
        pending().await
    })
    .await;
    assert!(!result.ok);
    assert_eq!(result.count, None);

    let completion = Completion.run(NativeStop(receiver)).await;
    assert!(!completion.ok);
    assert_eq!(completion.count, None);
}
