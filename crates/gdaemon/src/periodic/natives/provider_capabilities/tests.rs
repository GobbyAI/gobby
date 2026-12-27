//! The capability step reports a lost lease instead of a completed refresh.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::Utc;
use gobby_ai::providers::capabilities::CapabilityCoordinator;
use gobby_ai::providers::capabilities::collectors::{
    CapabilityCollector, CapabilityModel, CollectorFailure, CollectorRegistry, SourceSpec,
};
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_core::write_fence::WriteFence;
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::watch;

use super::super::{NativeContext, NativeStep, NativeStop};
use super::step;

const DEPLOYMENT: &str = "capability-step-fixture";
const LEASE_LOST: &str = "Provider capability lease was lost";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Loss {
    Superseded,
    Revoked,
}

/// Returns one model named after the number of times it was asked.
#[derive(Default)]
struct CountingCollector(AtomicU64);

impl CapabilityCollector for CountingCollector {
    fn sources(&self) -> Vec<SourceSpec> {
        vec![SourceSpec {
            key: "fixture-api".into(),
            url: None,
            required: true,
        }]
    }

    fn collect(&self) -> BoxFut<'_, Result<Vec<CapabilityModel>, CollectorFailure>> {
        let id = format!("model-{}", self.0.fetch_add(1, Ordering::SeqCst) + 1);
        Box::pin(async move { Ok(vec![CapabilityModel::new(id.clone(), id)]) })
    }
}

/// The step built from an admitted lease over a migrated database.
struct Lease {
    _database: RunDatabase,
    _home: TempDir,
    pool: Arc<Pool>,
    family: FamilyContext,
    step: Arc<dyn NativeStep>,
}

impl Lease {
    async fn admitted() -> Result<Self> {
        Self::with_collector("codex", Arc::new(CountingCollector::default())).await
    }

    async fn with_collector(
        provider: &str,
        collector: Arc<dyn CapabilityCollector>,
    ) -> Result<Self> {
        let database = tokio::task::spawn_blocking(migrated_database).await??;
        let pool = Arc::new(Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-capability-step-test".into(),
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

        // Each attempt reads a clock an hour later, so no attempt is inside the cooldown.
        let hours = AtomicU64::new(0);
        let collectors = CollectorRegistry::from([(provider.to_owned(), collector)]);
        let mut extensions = Extensions::new();
        extensions.insert(CapabilityCoordinator::new(
            Arc::clone(&pool),
            collectors,
            Arc::new(Utc::now),
            Arc::new(move || Duration::from_secs(3600 * hours.fetch_add(1, Ordering::SeqCst))),
            None,
        ));
        let home = tempfile::tempdir()?;
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let family = FamilyContext::new(ContextParts {
            publisher: FamilyContext::unconfigured().publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(Arc::clone(&pool)),
            config,
            home: home.path().to_owned(),
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions,
        });
        let step = step(&NativeContext {
            database_url: database.url(),
            home: home.path(),
            fence: Some(&fence),
            family: Some(&family),
            native_families: None,
            clock: None,
        })?;
        Ok(Self {
            _database: database,
            _home: home,
            pool,
            family,
            step,
        })
    }

    async fn lose(&self, loss: Loss) -> Result<()> {
        match loss {
            Loss::Superseded => {
                self.pool
                    .get()
                    .await?
                    .execute(
                        "UPDATE deployment_runtime SET fencing_epoch = 2 \
                         WHERE deployment_token = $1",
                        &[&DEPLOYMENT],
                    )
                    .await?;
            }
            Loss::Revoked => self.pool.revoke_fence(),
        }
        Ok(())
    }

    /// Runs the step once: whether it was ok, and its error.
    async fn run(&self) -> (bool, Option<String>) {
        // The sender outlives the run: a dropped one reads as a stop.
        let (_running, stop) = watch::channel(false);
        let outcome = self.step.run(NativeStop(stop)).await;
        (outcome.ok, outcome.error)
    }

    async fn codex_models(&self) -> Result<Vec<String>> {
        Ok(self
            .pool
            .get()
            .await?
            .query(
                "SELECT canonical_model FROM provider_model_capabilities \
                 WHERE provider = 'codex' ORDER BY canonical_model",
                &[],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect())
    }
}

pub(in super::super) fn migrated_database() -> Result<RunDatabase> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let identity = schema_identity();
    start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )
    .context("start a migrated run database")
}

#[tokio::test]
async fn capability_refresh_replays_recorded_source_failures() -> Result<()> {
    #[derive(Default)]
    struct FailingCollector(AtomicU64);

    impl CapabilityCollector for FailingCollector {
        fn sources(&self) -> Vec<SourceSpec> {
            vec![SourceSpec {
                key: "synthetic-capability-source".into(),
                url: None,
                required: true,
            }]
        }

        fn collect(&self) -> BoxFut<'_, Result<Vec<CapabilityModel>, CollectorFailure>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err(CollectorFailure { source_key: None }) })
        }
    }

    let corpus: Value = serde_json::from_str(include_str!(
        "../../../../../../tests/contracts/periodic/cases/families.json"
    ))?;
    let cases = corpus["groups"][super::STEP]["cases"].as_array().unwrap();
    let [case] = cases.as_slice() else {
        anyhow::bail!("expected one capability failure case");
    };
    for (provider, state) in [("claude", "stale"), ("droid", "error")] {
        let collector = Arc::new(FailingCollector::default());
        let lease = Lease::with_collector(provider, collector.clone()).await?;
        // Startup seeds the supported providers. The recording watches the subsequent
        // refresh iterations, so establish that baseline before counting effects.
        let coordinator = lease.family.extension::<CapabilityCoordinator>().unwrap();
        assert!(
            lease
                .pool
                .capture_fence()
                .scope(coordinator.prepare())
                .await
        );
        let effects = case["effects"].as_array().unwrap();
        assert_eq!(json!(effects.len()), case["iterations"]);
        let mut before = refresh_rows(&lease.pool).await?;
        for (index, effect) in effects.iter().enumerate() {
            assert_eq!(lease.run().await, (true, None));
            let after = refresh_rows(&lease.pool).await?;
            let changed: Vec<_> = after.iter().filter(|row| !before.contains(row)).collect();
            assert_eq!(
                json!(changed.len()),
                effect["provider_capability_refresh_state"]
            );
            assert_eq!(after.len(), before.len() + usize::from(index == 0));
            assert_eq!(
                changed[0],
                &json!({
                    "provider": provider,
                    "source_key": "synthetic-capability-source",
                    "state": state,
                    "attempts": index + 1,
                    "last_error": "Provider capability refresh failed"
                })
            );
            before = after;
        }
        assert_eq!(json!(collector.0.load(Ordering::SeqCst)), case["collects"]);
    }
    Ok(())
}

async fn refresh_rows(pool: &Pool) -> Result<Vec<Value>> {
    let rows = pool
        .get()
        .await?
        .query(
            "SELECT to_jsonb(watched) FROM (
            SELECT provider, source_key, state, attempts, last_error
            FROM provider_capability_refresh_state
        ) AS watched",
            &[],
        )
        .await?;
    Ok(rows.iter().map(|row| row.get(0)).collect())
}

#[tokio::test]
async fn lost_lease_fails_preparation_as_lost() -> Result<()> {
    let mut outcomes = Vec::new();
    for loss in [Loss::Superseded, Loss::Revoked] {
        let lease = Lease::admitted().await?;
        lease.lose(loss).await?;
        outcomes.push((loss, lease.run().await, lease.codex_models().await?));
    }

    let lost = (false, Some(LEASE_LOST.to_owned()));
    assert_eq!(
        outcomes,
        [
            (Loss::Superseded, lost.clone(), Vec::new()),
            (Loss::Revoked, lost, Vec::new()),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn lost_lease_fails_a_later_refresh_as_lost() -> Result<()> {
    let mut outcomes = Vec::new();
    for loss in [Loss::Superseded, Loss::Revoked] {
        let lease = Lease::admitted().await?;
        assert_eq!(lease.run().await, (true, None), "the valid lease refreshes");
        lease.lose(loss).await?;
        outcomes.push((loss, lease.run().await, lease.codex_models().await?));
    }

    let lost = (false, Some(LEASE_LOST.to_owned()));
    let last_good = vec!["model-1".to_owned()];
    assert_eq!(
        outcomes,
        [
            (Loss::Superseded, lost.clone(), last_good.clone()),
            (Loss::Revoked, lost, last_good),
        ]
    );
    Ok(())
}
