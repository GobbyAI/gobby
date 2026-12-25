//! Capability writes run under the serve pool's lease: a daemon whose lease was superseded or
//! revoked leaves its successor's catalog alone.

use std::sync::Arc;

use gobby_core::postgres_pool::Pool;
use gobby_core::write_fence::WriteFence;
use gobby_test_support::database::RunDatabase;
use serde_json::json;

use super::{
    Maintenance, SEED_CLOCK, insert_model, isolated_database, model_names, pool, source, success,
};

const DEPLOYMENT: &str = "capability-lease-fixture";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Loss {
    Superseded,
    Revoked,
}

const LOSSES: [Loss; 2] = [Loss::Superseded, Loss::Revoked];

/// A migrated database and a pool armed with the deployment's current epoch.
async fn leased() -> Option<(RunDatabase, Arc<Pool>)> {
    let database = tokio::task::spawn_blocking(isolated_database)
        .await
        .unwrap()?;
    let pool = pool(database.url());
    pool.get()
        .await
        .unwrap()
        .execute(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret) \
             VALUES ($1, 1, 'synthetic')",
            &[&DEPLOYMENT],
        )
        .await
        .unwrap();
    pool.rebind_fence(WriteFence::new(DEPLOYMENT, 1));
    Some((database, pool))
}

async fn lose(pool: &Pool, loss: Loss) {
    match loss {
        Loss::Superseded => {
            pool.get()
                .await
                .unwrap()
                .execute(
                    "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = $1",
                    &[&DEPLOYMENT],
                )
                .await
                .unwrap();
        }
        Loss::Revoked => pool.revoke_fence(),
    }
}

/// Every row of both capability tables, whole.
async fn stored(pool: &Pool) -> Vec<String> {
    pool.get()
        .await
        .unwrap()
        .query(
            "SELECT 'model ' || to_jsonb(m)::text FROM provider_model_capabilities m \
             UNION ALL \
             SELECT 'source ' || to_jsonb(s)::text FROM provider_capability_refresh_state s \
             ORDER BY 1",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|row| row.get(0))
        .collect()
}

/// The successor's catalog: one model and its healthy source.
async fn insert_last_good(pool: &Pool) {
    insert_model(pool, "codex", "model-kept").await;
    pool.get()
        .await
        .unwrap()
        .execute(
            "INSERT INTO provider_capability_refresh_state \
             (provider, source_key, state, attempts, generation) \
             VALUES ('codex', 'provider-api', 'ok', 1, 1)",
            &[],
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn lost_lease_refresh_publishes_nothing() {
    let mut wrote = Vec::new();
    for loss in LOSSES {
        let Some((_database, pool)) = leased().await else {
            return;
        };
        insert_last_good(&pool).await;
        let before = stored(&pool).await;
        assert_eq!(before.len(), 2);
        lose(&pool, loss).await;

        let service = Maintenance::new(&pool);
        let attempted = service
            .refresh("codex", 100.0, Box::pin(async { success("model-late") }))
            .await;

        assert!(attempted, "{loss:?}: the collector ran");
        if stored(&pool).await != before {
            wrote.push(loss);
        }
    }
    assert_eq!(wrote, [], "a lost lease published a snapshot");
}

#[tokio::test]
async fn lost_lease_refresh_records_no_failure() {
    let mut wrote = Vec::new();
    for loss in LOSSES {
        let Some((_database, pool)) = leased().await else {
            return;
        };
        insert_last_good(&pool).await;
        let before = stored(&pool).await;
        assert_eq!(before.len(), 2);
        lose(&pool, loss).await;

        let service = Maintenance::new(&pool);
        let attempted = service
            .refresh(
                "codex",
                100.0,
                Box::pin(async { json!({"error": {"source_key": "provider-api"}}) }),
            )
            .await;

        assert!(attempted, "{loss:?}: the collector ran");
        if stored(&pool).await != before {
            wrote.push(loss);
        }
    }
    assert_eq!(wrote, [], "a lost lease recorded a failure");
}

#[tokio::test]
async fn lost_lease_prepare_writes_no_seed() {
    let mut wrote = Vec::new();
    for loss in LOSSES {
        let Some((_database, pool)) = leased().await else {
            return;
        };
        lose(&pool, loss).await;

        let service = Maintenance::new(&pool);
        let prepared = service.prepare(SEED_CLOCK, Box::pin(async {})).await;

        if prepared || !stored(&pool).await.is_empty() {
            wrote.push(loss);
        }
    }
    assert_eq!(wrote, [], "a lost lease seeded the catalog");
}

#[tokio::test]
async fn valid_lease_seeds_publishes_and_records_failures() {
    let Some((_database, pool)) = leased().await else {
        return;
    };
    let service = Maintenance::new(&pool);

    assert!(service.prepare(SEED_CLOCK, Box::pin(async {})).await);
    assert!(!model_names(&pool, "claude").await.is_empty());

    service
        .refresh("codex", 100.0, Box::pin(async { success("model-new") }))
        .await;
    assert_eq!(model_names(&pool, "codex").await, ["model-new"]);

    service
        .refresh(
            "codex",
            200.0,
            Box::pin(async { json!({"error": {"source_key": "provider-api"}}) }),
        )
        .await;
    assert_eq!(model_names(&pool, "codex").await, ["model-new"]);
    assert_eq!(
        source(&pool, "codex", "provider-api").await,
        Some(json!({
            "state": "stale",
            "attempts": 2,
            "last_error": "Provider capability refresh failed",
        }))
    );
}
