//! Dormant model-capability maintenance, exercised only with synthetic catalog data.
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
use tokio::sync::Barrier;

use super::config::isolated_database;

const SEED_CLOCK: &str = "2026-08-04T12:00:00+00:00";

fn vector(id: &str) -> Value {
    let recording: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/fixtures/ai_1c/collectors.json"
    ))
    .unwrap();
    recording["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["id"] == id)
        .unwrap()
        .clone()
}

fn pool(url: &str) -> Arc<Pool> {
    Arc::new(
        Pool::build(
            url,
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-ai-maintenance-test".into(),
                acquire_timeout: Duration::from_secs(10),
            },
        )
        .unwrap(),
    )
}

async fn model_names(pool: &Pool, provider: &str) -> Vec<String> {
    pool.get()
        .await
        .unwrap()
        .query(
            "SELECT canonical_model FROM provider_model_capabilities WHERE provider = $1 ORDER BY canonical_model",
            &[&provider],
        )
        .await
        .unwrap()
        .iter()
        .map(|row| row.get(0))
        .collect()
}

async fn source(pool: &Pool, provider: &str, key: &str) -> Option<Value> {
    pool.get()
        .await
        .unwrap()
        .query_opt(
            "SELECT state, attempts, last_error FROM provider_capability_refresh_state WHERE provider = $1 AND source_key = $2",
            &[&provider, &key],
        )
        .await
        .unwrap()
        .map(|row| {
            json!({"state": row.get::<_, String>(0), "attempts": row.get::<_, i32>(1), "last_error": row.get::<_, Option<String>>(2)})
        })
}

async fn insert_model(pool: &Pool, provider: &str, name: &str) {
    pool.get().await.unwrap().execute(
        "INSERT INTO provider_model_capabilities (provider, canonical_model, display_name, generation, provenance) VALUES ($1, $2, $2, 1, '{}'::jsonb)",
        &[&provider, &name],
    ).await.unwrap();
}

// The branch has no dormant coordinator yet. This test-local adapter expresses
// its current unavailable behavior; green replaces these bodies with calls to
// the real coordinator and collector/audit injection, retaining assertions.
struct Maintenance<'a> {
    _pool: &'a Arc<Pool>,
}

impl<'a> Maintenance<'a> {
    fn new(pool: &'a Arc<Pool>) -> Self {
        Self { _pool: pool }
    }

    async fn prepare(&self, _clock: &str, _before_publish: BoxFut<'_, ()>) -> bool {
        false
    }

    async fn refresh(&self, _provider: &str, _at: f64, _collector: BoxFut<'_, Value>) -> bool {
        false
    }

    async fn audit(&self, _input: Value) -> Vec<Value> {
        Vec::new()
    }

    fn audit_calls(&self) -> usize {
        0
    }

    fn fail_audit(&self) {}
}

fn success(model: &str) -> Value {
    json!({"models": [model], "sources": [{"source_key": "provider-api", "required": true}]})
}

#[tokio::test]
async fn capability_seed_and_cooldown_match_python() {
    let Some(database) = tokio::task::spawn_blocking(isolated_database)
        .await
        .unwrap()
    else {
        return;
    };
    let pool = pool(database.url());
    let service = Maintenance::new(&pool);
    insert_model(&pool, "claude", "claude-live-model").await;
    service.prepare(SEED_CLOCK, Box::pin(async {})).await;
    for row in vector("refresh_prepare_seed")["expect"]["result"]["seeded"]
        .as_array()
        .unwrap()
    {
        let provider = row["provider"].as_str().unwrap();
        let mut expected: Vec<String> = serde_json::from_value(row["models"].clone()).unwrap();
        expected.sort();
        assert_eq!(
            model_names(&pool, provider).await,
            expected,
            "seed {provider}"
        );
        let state = &row["sources"][0];
        assert_eq!(
            source(&pool, provider, state["source_key"].as_str().unwrap()).await,
            Some(json!({"state":"stale","attempts":0,"last_error":null}))
        );
        let observed: Vec<String> = pool.get().await.unwrap().query(
            "SELECT DISTINCT provenance->'canonical_model'->>'observed_at' FROM provider_model_capabilities WHERE provider = $1",
            &[&provider],
        ).await.unwrap().iter().map(|row| row.get(0)).collect();
        assert_eq!(observed, [SEED_CLOCK]);
    }
    assert_eq!(model_names(&pool, "claude").await, ["claude-live-model"]);
    let expected = vector("refresh_provider_cooldown");
    let collections = AtomicUsize::new(0);
    for request in expected["expect"]["result"]["requests"].as_array().unwrap() {
        let provider = request["provider"].as_str().unwrap();
        let at = request["at"].as_f64().unwrap();
        assert_eq!(
            service
                .refresh(
                    provider,
                    at,
                    Box::pin(async {
                        collections.fetch_add(1, Ordering::SeqCst);
                        success("model-a")
                    })
                )
                .await,
            request["ran"].as_bool().unwrap(),
            "{provider} at {at}"
        );
        assert_eq!(
            collections.load(Ordering::SeqCst),
            request["collections"].as_u64().unwrap() as usize
        );
    }
    assert!(
        service
            .refresh("droid", 160.0, Box::pin(async { success("other-model") }))
            .await,
        "independent provider cooldown"
    );
    assert_eq!(
        source(&pool, "codex", "provider-api").await,
        Some(json!({"state":"ok","attempts":2,"last_error":null}))
    );
}

#[tokio::test]
async fn capability_seed_never_overwrites_peer_snapshot() {
    let Some(database) = tokio::task::spawn_blocking(isolated_database)
        .await
        .unwrap()
    else {
        return;
    };
    let pool = pool(database.url());
    let service = Maintenance::new(&pool);
    service
        .prepare(
            SEED_CLOCK,
            Box::pin(insert_model(&pool, "agy", "peer-model")),
        )
        .await;
    assert_eq!(
        model_names(&pool, "agy").await,
        ["peer-model"],
        "peer publication wins after seed absence check"
    );
    assert!(
        !model_names(&pool, "droid").await.is_empty(),
        "other seed still published"
    );
}

#[tokio::test]
async fn capability_parallel_publications_count_attempts_under_one_lock() {
    let Some(database) = tokio::task::spawn_blocking(isolated_database)
        .await
        .unwrap()
    else {
        return;
    };
    let pool = pool(database.url());
    let first = Maintenance::new(&pool);
    let second = Maintenance::new(&pool);
    let held = Barrier::new(2);
    let both = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            first.refresh(
                "codex",
                100.0,
                Box::pin(async {
                    held.wait().await;
                    success("model-a")
                })
            ),
            second.refresh(
                "codex",
                100.0,
                Box::pin(async {
                    held.wait().await;
                    success("model-b")
                })
            ),
        )
    })
    .await
    .unwrap();
    assert_eq!(both, (true, true), "both independent collections complete");
    assert_eq!(
        source(&pool, "codex", "provider-api").await,
        Some(json!({"state":"ok","attempts":2,"last_error":null}))
    );
    assert_eq!(
        model_names(&pool, "codex").await.len(),
        1,
        "one complete snapshot"
    );
}

#[tokio::test]
async fn capability_failures_keep_last_good_and_store_fixed_reason() {
    let Some(database) = tokio::task::spawn_blocking(isolated_database)
        .await
        .unwrap()
    else {
        return;
    };
    let pool = pool(database.url());
    let service = Maintenance::new(&pool);
    insert_model(&pool, "codex", "model-kept").await;
    pool.get().await.unwrap().execute(
        "INSERT INTO provider_capability_refresh_state (provider, source_key, state, attempts, generation) VALUES ('codex', 'provider-api', 'ok', 1, 1), ('codex', 'local-cache', 'ok', 1, 1)", &[],
    ).await.unwrap();
    service.refresh("codex", 100.0, Box::pin(async { json!({"sources":[{"source_key":"provider-api","required":true},{"source_key":"local-cache","required":false}],"error":{"source_key":"local-cache","message":"fixture source read failed"}}) })).await;
    assert_eq!(model_names(&pool, "codex").await, ["model-kept"]);
    assert_eq!(
        source(&pool, "codex", "local-cache").await,
        Some(
            json!({"state":"stale","attempts":2,"last_error":"Provider capability refresh failed"})
        )
    );
    assert_eq!(
        source(&pool, "codex", "provider-api").await,
        Some(json!({"state":"ok","attempts":1,"last_error":null}))
    );
}

#[tokio::test]
async fn capability_coverage_audit_matches_python() {
    let Some(database) = tokio::task::spawn_blocking(isolated_database)
        .await
        .unwrap()
    else {
        return;
    };
    let pool = pool(database.url());
    let service = Maintenance::new(&pool);
    let mut models: Vec<String> = (0..12).map(|n| format!("missing-{n:02}")).collect();
    models.extend(
        [
            "matrix-model",
            "registry-model",
            "alias-ok",
            "alias-missing",
            "local-model",
        ]
        .map(str::to_owned),
    );
    let input = json!({"provider":"codex","models":models,"matrix_resolved":["matrix-model"],"registry_resolved":["registry-model"],"aliases":{"alias-ok":"registry-model","alias-missing":"missing-target"},"excluded":["local-model"],"local_namespace":"__local_context__:fixture"});
    let report = service.audit(input.clone()).await;
    assert_eq!(
        report,
        vec![
            json!({"kind":"unresolved","count":13,"sample":["alias-missing","missing-00","missing-01","missing-02","missing-03","missing-04","missing-05","missing-06","missing-07","missing-08"],"omitted":3}),
            json!({"kind":"missing_targets","count":1,"sample":["alias-missing -> missing-target"],"omitted":0}),
        ]
    );
    assert!(
        service.audit(input).await.is_empty(),
        "unchanged sets do not log again"
    );
    assert_eq!(
        service.audit(json!({"provider":"codex","models":[]})).await,
        vec![
            json!({"kind":"coverage_recovered"}),
            json!({"kind":"alias_targets_recovered"})
        ]
    );
    let service = Maintenance::new(&pool);
    service.prepare(SEED_CLOCK, Box::pin(async {})).await;
    assert_eq!(service.audit_calls(), 1, "audit at startup");
    assert!(
        service
            .refresh("codex", 100.0, Box::pin(async { success("model-a") }))
            .await
    );
    assert_eq!(
        service.audit_calls(),
        2,
        "audit after successful collection"
    );
    service.refresh("codex", 160.0, Box::pin(async { json!({"sources":[{"source_key":"provider-api","required":true}],"error":{"message":"fixture failure"}}) })).await;
    assert_eq!(service.audit_calls(), 2, "failed collection does not audit");
    service.fail_audit();
    assert!(
        service
            .refresh("codex", 220.0, Box::pin(async { success("model-b") }))
            .await
    );
    assert_eq!(service.audit_calls(), 3, "audit attempted after commit");
    assert_eq!(
        model_names(&pool, "codex").await,
        ["model-b"],
        "audit failure cannot undo publication"
    );
}
