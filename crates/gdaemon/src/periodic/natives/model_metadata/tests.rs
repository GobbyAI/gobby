//! A refresh publishes only under the lease it was built with.

use std::cell::Cell;
use std::future::pending;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::Result;
use axum::http::StatusCode;
use gobby_ai::providers::capabilities::coverage::AuditFailure;
use gobby_core::postgres_pool::PoolSettings;
use gobby_core::route_family::BoxFut;
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};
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

/// A step bound to an admitted lease over its own migrated database.
struct Lease {
    _database: RunDatabase,
    pool: Arc<Pool>,
    step: Refresh,
}

impl Lease {
    async fn admitted(auditor: Arc<dyn CoverageAudit>) -> Result<Self> {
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
        let step = bind(Arc::clone(&pool), &fence, auditor)?;
        Ok(Self {
            _database: database,
            pool,
            step,
        })
    }

    async fn refreshed() -> Result<Self> {
        let lease = Self::admitted(Arc::new(NoAudit)).await?;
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

    async fn snapshot(&self) -> Result<Value> {
        let row = self.pool.get().await?.query_one(
            "SELECT COALESCE(jsonb_object_agg(model, context_length), '{}'::jsonb) FROM model_metadata",
            &[],
        ).await?;
        Ok(row.get(0))
    }
}

struct RecordingAudit {
    calls: AtomicUsize,
    failing: bool,
}

impl CoverageAudit for RecordingAudit {
    fn audit(&self) -> BoxFut<'_, Result<(), AuditFailure>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {
            if self.failing {
                Err(AuditFailure)
            } else {
                Ok(())
            }
        })
    }
}

/// The corpus counts changed keys, including inserts and removals, once each.
async fn replay_batch(lease: &Lease, fetch: &Value, effect: &Value) -> Result<()> {
    let before = lease.snapshot().await?;
    let response = HostResponse {
        status: StatusCode::OK,
        headers: Default::default(),
        body: json!({"data": fetch}).to_string().into(),
    };
    let (published, _) = lease.run(async |_| Ok(response)).await;
    let after = lease.snapshot().await?;
    let old = before.as_object().unwrap();
    let new = after.as_object().unwrap();
    let changed = old
        .iter()
        .filter(|(key, value)| new.get(*key) != Some(*value))
        .count()
        + new.keys().filter(|key| !old.contains_key(*key)).count();
    assert_eq!(json!(changed), effect["model_metadata"]);
    assert_eq!(published, changed > 0);
    if published {
        let expected = fetch
            .as_array()
            .unwrap()
            .iter()
            .map(|model| {
                (
                    model["id"].as_str().unwrap().to_owned(),
                    model["context_length"].clone(),
                )
            })
            .collect::<serde_json::Map<_, _>>();
        assert_eq!(new, &expected);
    }
    Ok(())
}

#[tokio::test]
async fn model_metadata_replays_recorded_family_iterations() -> Result<()> {
    let corpus: Value = serde_json::from_str(include_str!(
        "../../../../../../../tests/contracts/periodic/cases/families.json"
    ))?;
    let cases = corpus["groups"][GROUP]["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 5);
    for case in cases {
        let audit = Arc::new(RecordingAudit {
            calls: AtomicUsize::new(0),
            failing: case["auditor"] == "failing",
        });
        let auditor: Arc<dyn CoverageAudit> = if case["auditor"].is_null() {
            Arc::new(NoAudit)
        } else {
            audit.clone()
        };
        let lease = Lease::admitted(auditor).await?;
        for seed in case["seed"].as_array().unwrap() {
            let context_length = i32::try_from(seed["context_length"].as_i64().unwrap())?;
            lease
                .pool
                .get()
                .await?
                .execute(
                    "INSERT INTO model_metadata (model, context_length) VALUES ($1, $2)",
                    &[&seed["model"].as_str().unwrap(), &context_length],
                )
                .await?;
        }
        let batches = case["fetches"].as_array().unwrap();
        let effects = case["effects"].as_array().unwrap();
        assert_eq!(json!(batches.len()), case["iterations"]);
        assert_eq!(batches.len(), effects.len());
        for (batch, effect) in batches.iter().zip(effects) {
            replay_batch(&lease, batch, effect).await?;
        }
        assert_eq!(json!(audit.calls.load(Ordering::SeqCst)), case["audits"]);
        let control = &case["control"];
        if !control.is_null() {
            replay_batch(&lease, &control["fetches"][0], &control["effects"]).await?;
            assert_eq!(audit.calls.load(Ordering::SeqCst), 1);
        }
    }
    Ok(())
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
