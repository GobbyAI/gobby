//! Dormant model-capability maintenance, exercised only with synthetic catalog data.
#[path = "maintenance/endpoint_health.rs"]
mod endpoint_health;
#[path = "maintenance/lease_fence.rs"]
mod lease_fence;
#[path = "maintenance/metadata.rs"]
mod metadata;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use gobby_ai::config::AiConfigSnapshot;
use gobby_ai::providers::capabilities::{
    CapabilityCoordinator,
    collectors::{
        CapabilityCollector, CapabilityModel, CollectorFailure, CollectorRegistry, SourceSpec,
    },
    coverage::{
        AuditFailure, Candidate, CoverageAudit, CoverageAuditor, CoverageInput, StoreCoverageAudit,
        audit_store,
    },
};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_runtime::config::ActiveState;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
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

struct ScriptedCollector {
    sources: Mutex<Vec<SourceSpec>>,
    next: Mutex<Option<BoxFut<'static, Value>>>,
}

impl ScriptedCollector {
    fn new() -> Self {
        Self {
            sources: Mutex::new(vec![SourceSpec {
                key: "provider-api".into(),
                url: None,
                required: true,
            }]),
            next: Mutex::new(None),
        }
    }
}

impl CapabilityCollector for ScriptedCollector {
    fn sources(&self) -> Vec<SourceSpec> {
        self.sources.lock().unwrap().clone()
    }

    fn collect(&self) -> BoxFut<'_, Result<Vec<CapabilityModel>, CollectorFailure>> {
        let next = self
            .next
            .lock()
            .unwrap()
            .take()
            .expect("scripted collector outcome");
        Box::pin(async move {
            let outcome = next.await;
            if let Some(error) = outcome.get("error") {
                return Err(CollectorFailure {
                    source_key: error["source_key"].as_str().map(str::to_owned),
                });
            }
            Ok(outcome["models"]
                .as_array()
                .unwrap()
                .iter()
                .map(|model| {
                    let id = model.as_str().unwrap();
                    CapabilityModel::new(id.into(), id.into())
                })
                .collect())
        })
    }
}

#[derive(Default)]
struct AuditProbe {
    calls: AtomicUsize,
    fail: AtomicBool,
}

impl CoverageAudit for AuditProbe {
    fn audit(&self) -> BoxFut<'_, Result<(), AuditFailure>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail.load(Ordering::SeqCst) {
                Err(AuditFailure)
            } else {
                Ok(())
            }
        })
    }
}

struct Maintenance {
    coordinator: CapabilityCoordinator,
    seed_clock: Arc<Mutex<DateTime<Utc>>>,
    recollect_clock: Arc<Mutex<Duration>>,
    collectors: BTreeMap<&'static str, Arc<ScriptedCollector>>,
    auditor: CoverageAuditor,
    audit_probe: Arc<AuditProbe>,
}

impl Maintenance {
    fn new(pool: &Arc<Pool>) -> Self {
        let seed_clock = Arc::new(Mutex::new(SEED_CLOCK.parse().unwrap()));
        let recollect_clock = Arc::new(Mutex::new(Duration::ZERO));
        let collectors: BTreeMap<_, _> = ["codex", "droid"]
            .into_iter()
            .map(|provider| (provider, Arc::new(ScriptedCollector::new())))
            .collect();
        let registry: CollectorRegistry = collectors
            .iter()
            .map(|(provider, collector)| {
                (
                    provider.to_string(),
                    collector.clone() as Arc<dyn CapabilityCollector>,
                )
            })
            .collect();
        let audit_probe = Arc::new(AuditProbe::default());
        let coordinator = CapabilityCoordinator::new(
            pool.clone(),
            registry,
            {
                let clock = seed_clock.clone();
                Arc::new(move || *clock.lock().unwrap())
            },
            {
                let clock = recollect_clock.clone();
                Arc::new(move || *clock.lock().unwrap())
            },
            Some(audit_probe.clone()),
        );
        Self {
            coordinator,
            seed_clock,
            recollect_clock,
            collectors,
            auditor: CoverageAuditor::default(),
            audit_probe,
        }
    }

    fn add_source(&self, provider: &str, key: &str, required: bool) {
        self.collectors[provider]
            .sources
            .lock()
            .unwrap()
            .push(SourceSpec {
                key: key.into(),
                url: None,
                required,
            });
    }

    async fn prepare(&self, clock: &str, before_publish: BoxFut<'_, ()>) -> bool {
        *self.seed_clock.lock().unwrap() = clock.parse().unwrap();
        self.coordinator
            .prepare_with_seed_hook(before_publish)
            .await
    }

    async fn refresh(&self, provider: &str, at: f64, collector: BoxFut<'static, Value>) -> bool {
        *self.recollect_clock.lock().unwrap() = Duration::from_secs_f64(at);
        if let Some(script) = self.collectors.get(provider) {
            *script.next.lock().unwrap() = Some(collector);
        }
        self.coordinator.refresh_provider(provider).await
    }

    async fn audit(&self, input: Value) -> Vec<Value> {
        let provider = input["provider"].as_str().unwrap();
        let matrix = input["matrix_resolved"].as_array();
        let mut models: Vec<_> = input["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|model| Candidate {
                provider: provider.into(),
                model: model.as_str().unwrap().into(),
                context_length: matrix
                    .is_some_and(|items| items.contains(model))
                    .then_some(1),
            })
            .collect();
        if let Some(namespace) = input["local_namespace"].as_str() {
            models.push(Candidate {
                provider: namespace.into(),
                model: "synthetic-local".into(),
                context_length: None,
            });
        }
        let registry_context = input["registry_resolved"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|model| (model.as_str().unwrap().into(), 1))
            .collect();
        let aliases = input["aliases"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(model, target)| {
                (
                    (provider.into(), model.clone()),
                    target.as_str().unwrap().into(),
                )
            })
            .collect();
        let excluded = input["excluded"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|model| (provider.into(), model.as_str().unwrap().into()))
            .collect();
        self.auditor
            .audit(&CoverageInput {
                models,
                registry_context,
                aliases,
                excluded,
            })
            .iter()
            .map(|notice| serde_json::to_value(notice).unwrap())
            .collect()
    }

    fn audit_calls(&self) -> usize {
        self.audit_probe.calls.load(Ordering::SeqCst)
    }

    fn fail_audit(&self) {
        self.audit_probe.fail.store(true, Ordering::SeqCst);
    }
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
    let mut recording = vector("refresh_prepare_seed");
    let seeded = recording["expect"]["result"]["seeded"]
        .as_array_mut()
        .unwrap();
    for (provider, digest) in [
        (
            "agy",
            "314607d89a840f77c21e36410864f169c5c9ea695a82d57517b7ae7e5fa7c9b9",
        ),
        (
            "droid",
            "82a8db48d6109ed5360107f09d0451cfc5e547cc41def2c10d91a4c6c86a6c8f",
        ),
    ] {
        let row = seeded
            .iter_mut()
            .find(|row| row["provider"] == provider)
            .expect("recorded seed provider");
        let models = row["models"].as_array_mut().expect("recorded model ids");
        assert!(!models.is_empty(), "recorded {provider} seed was nonempty");
        let actual_digest: String = Sha256::digest(serde_json::to_vec(models).unwrap())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(
            actual_digest, digest,
            "exact recorded model ids for {provider}"
        );
        // Operator ruling: no hardcoded AGY or Droid models. Patch only this
        // recorded field; the digest guards the exact ordered original IDs.
        models.clear();
    }
    for row in seeded {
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
        assert!(observed.is_empty(), "empty model set has no provenance");
    }
    assert_eq!(model_names(&pool, "claude").await, ["claude-live-model"]);
    let expected = vector("refresh_provider_cooldown");
    let collections = Arc::new(AtomicUsize::new(0));
    for request in expected["expect"]["result"]["requests"].as_array().unwrap() {
        let provider = request["provider"].as_str().unwrap();
        let at = request["at"].as_f64().unwrap();
        let counter = collections.clone();
        assert_eq!(
            service
                .refresh(
                    provider,
                    at,
                    Box::pin(async move {
                        counter.fetch_add(1, Ordering::SeqCst);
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
async fn scheduled_capability_refresh_keeps_last_good_and_recollect_cooldown() {
    let Some(database) = tokio::task::spawn_blocking(isolated_database)
        .await
        .unwrap()
    else {
        return;
    };
    let pool = pool(database.url());
    let service = Maintenance::new(&pool);
    assert!(
        service
            .refresh(
                "codex",
                100.0,
                Box::pin(async { success("codex-last-good") })
            )
            .await
    );
    *service.collectors["codex"].next.lock().unwrap() = Some(Box::pin(async {
        json!({"error": {"source_key": "provider-api"}})
    }));
    *service.collectors["droid"].next.lock().unwrap() =
        Some(Box::pin(async { success("droid-refreshed") }));
    service.coordinator.refresh_all().await;
    assert_eq!(model_names(&pool, "codex").await, ["codex-last-good"]);
    assert_eq!(model_names(&pool, "droid").await, ["droid-refreshed"]);
    assert!(
        !service
            .refresh("codex", 120.0, Box::pin(async { success("too-early") }))
            .await
    );
}

#[tokio::test]
async fn capability_claude_cold_seed_uses_short_names() {
    let Some(database) = tokio::task::spawn_blocking(isolated_database)
        .await
        .unwrap()
    else {
        return;
    };
    let pool = pool(database.url());
    let service = Maintenance::new(&pool);
    service.prepare(SEED_CLOCK, Box::pin(async {})).await;
    assert_eq!(
        model_names(&pool, "claude").await,
        ["fable", "haiku", "opus", "sonnet"]
    );
    let rows = pool.get().await.unwrap().query(
        "SELECT canonical_model, display_name, aliases::text, supported_efforts::text, reasoning, default_effort, provenance->'canonical_model'->>'observed_at' FROM provider_model_capabilities WHERE provider = 'claude' ORDER BY canonical_model",
        &[],
    ).await.unwrap();
    for (row, (model, display, aliases)) in rows.iter().zip([
        ("fable", "Claude Fable", json!([])),
        ("haiku", "Claude Haiku", json!([])),
        ("opus", "Claude Opus", json!(["opus[1m]", "opusplan"])),
        ("sonnet", "Claude Sonnet", json!(["sonnet[1m]"])),
    ]) {
        assert_eq!(row.get::<_, String>(0), model);
        assert_eq!(row.get::<_, String>(1), display);
        assert_eq!(
            serde_json::from_str::<Value>(&row.get::<_, String>(2)).unwrap(),
            aliases
        );
        assert_eq!(
            serde_json::from_str::<Value>(&row.get::<_, String>(3)).unwrap(),
            json!(["low", "medium", "high", "xhigh", "max"])
        );
        assert_eq!(row.get::<_, String>(4), "known");
        assert_eq!(row.get::<_, Option<String>>(5), None);
        assert_eq!(row.get::<_, String>(6), SEED_CLOCK);
    }
    for key in ["models-overview", "model-config", "effort-docs"] {
        assert_eq!(
            source(&pool, "claude", key).await,
            Some(json!({"state":"stale","attempts":0,"last_error":null}))
        );
    }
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
            Box::pin(insert_model(&pool, "claude", "peer-model")),
        )
        .await;
    assert_eq!(
        model_names(&pool, "claude").await,
        ["peer-model"],
        "peer publication wins after seed absence check"
    );
    for (provider, key) in [("agy", "bundled"), ("droid", "factory-models")] {
        assert!(model_names(&pool, provider).await.is_empty());
        assert_eq!(
            source(&pool, provider, key).await,
            Some(json!({"state":"stale","attempts":0,"last_error":null}))
        );
    }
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
    let held = Arc::new(Barrier::new(2));
    let second_held = held.clone();
    let both = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            first.refresh(
                "codex",
                100.0,
                Box::pin(async move {
                    held.wait().await;
                    success("model-a")
                })
            ),
            second.refresh(
                "codex",
                100.0,
                Box::pin(async move {
                    second_held.wait().await;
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
    service.add_source("codex", "local-cache", false);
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

// The audit reads only supported providers' snapshots.
const STORE_PROVIDER: &str = "codex";
const STORE_MACHINE: &str = "40000000-0000-4000-8000-0000000000aa";

fn store_audit_config() -> AiConfigSnapshot {
    let active = json!({
        "ai.model_metadata_aliases": [
            {"provider": STORE_PROVIDER, "provider_model_id": "synthetic-alias-ok", "openrouter_model_id": "synthetic-alias-target"},
            {"provider": STORE_PROVIDER, "provider_model_id": "synthetic-alias-gap", "openrouter_model_id": "synthetic-missing-target"},
        ],
        "ai.generation.endpoints.fixture-local.api_base": "http://127.0.0.1:9/v1",
        "ai.generation.endpoints.fixture-local.model": "synthetic-local-model",
        "ai.generation.endpoints.fixture-local.protocol": "openai-compatible",
        // A CLI feature candidate routed through the local endpoint names the exact local tuple.
        "session_summary.candidates": [format!("{STORE_PROVIDER}/endpoint:fixture-local/synthetic-routed-model")],
    });
    AiConfigSnapshot::from_active(
        ActiveState {
            revision: 1,
            document: serde_json::from_value(json!({
                "desired_values": {},
                "active_values": active,
                "desired_overrides": {},
                "pending_restart_keys": [],
                "failed_live_keys": {},
                "desired_bindings": {},
                "active_bindings": {},
            }))
            .unwrap(),
        },
        "store-audit-fixture",
    )
    .unwrap()
}

async fn store_coverage_audit(
    pool: &Pool,
    config: &AiConfigSnapshot,
    machine_id: &str,
    auditor: &CoverageAuditor,
) -> Vec<Value> {
    audit_store(pool, config, machine_id, auditor)
        .await
        .expect("the store audit reads its snapshot")
        .iter()
        .map(|notice| serde_json::to_value(notice).unwrap())
        .collect()
}

#[tokio::test]
async fn capability_coverage_audit_reads_published_store() {
    let database = tokio::task::spawn_blocking(isolated_database)
        .await
        .unwrap()
        .expect("DATABASE_URL must name the isolated test hub");
    let pool = pool(database.url());
    pool.get()
        .await
        .unwrap()
        .execute(
            "INSERT INTO provider_model_capabilities
             (provider, canonical_model, display_name, aliases, context_length, generation, provenance)
             VALUES ('codex', 'synthetic-matrix', 'Matrix', '[]', 200000, 1, '{}'),
                    ('codex', 'Synthetic-Exact', 'Exact', '[]', NULL, 1, '{}'),
                    ('codex', 'synthetic-alias-ok', 'Alias', '[]', NULL, 1, '{}'),
                    ('codex', 'synthetic-alias-gap', 'Gap', '[]', NULL, 1, '{}'),
                    ('codex', 'synthetic-unaliased', 'Unaliased', '[]', NULL, 1, '{}'),
                    ('codex', 'synthetic-routed-model', 'Routed', '[]', NULL, 1, '{}'),
                    ('codex', 'openai/Synthetic-Vendor', 'Vendor', '[]', NULL, 1, '{}'),
                    ('endpoint:fixture-local', 'synthetic-local-model', 'Local', '[]', NULL, 1, '{}'),
                    ('__local_context__:fixture', 'synthetic-namespace-model', 'Namespace', '[]', NULL, 1, '{}')",
            &[],
        )
        .await
        .unwrap();
    insert_context_metadata(&pool, "synthetic-exact", 160000).await;
    insert_context_metadata(&pool, "synthetic-alias-target", 320000).await;
    // Supplementary control: a known vendor prefix is stripped and the rest matches in case.
    insert_context_metadata(&pool, "Synthetic-Vendor", 128000).await;
    let mut seeded = model_names(&pool, STORE_PROVIDER).await;
    seeded.sort();
    assert_eq!(
        seeded,
        [
            "Synthetic-Exact",
            "openai/Synthetic-Vendor",
            "synthetic-alias-gap",
            "synthetic-alias-ok",
            "synthetic-matrix",
            "synthetic-routed-model",
            "synthetic-unaliased"
        ],
        "the autocommitted seed is visible before the audit"
    );
    assert_eq!(
        model_names(&pool, "endpoint:fixture-local").await,
        ["synthetic-local-model"]
    );
    assert_eq!(
        model_names(&pool, "__local_context__:fixture").await,
        ["synthetic-namespace-model"]
    );
    let config = Arc::new(store_audit_config());
    let auditor = Arc::new(CoverageAuditor::default());
    assert_eq!(
        store_coverage_audit(&pool, &config, STORE_MACHINE, &auditor).await,
        vec![
            json!({"kind":"unresolved","count":3,"sample":["Synthetic-Exact","synthetic-alias-gap","synthetic-unaliased"],"omitted":0}),
            json!({"kind":"missing_targets","count":1,"sample":["synthetic-alias-gap -> synthetic-missing-target"],"omitted":0}),
        ],
        "matrix, a resolved alias and the routed local tuple are covered; metadata matches in exact \
         case only; the unsupported endpoint provider and the local namespace are not audited"
    );
    assert!(
        store_coverage_audit(&pool, &config, STORE_MACHINE, &auditor)
            .await
            .is_empty(),
        "an unchanged store does not report again"
    );
    insert_context_metadata(&pool, "synthetic-missing-target", 64000).await;
    insert_context_metadata(&pool, "synthetic-unaliased", 32000).await;
    insert_context_metadata(&pool, "Synthetic-Exact", 96000).await;
    assert_eq!(
        store_coverage_audit(&pool, &config, STORE_MACHINE, &auditor).await,
        vec![
            json!({"kind":"coverage_recovered"}),
            json!({"kind":"alias_targets_recovered"})
        ],
        "committed metadata repairs, the exact-case row included, are read on the next audit"
    );
    // Supplementary control: the trait-bound audit captures its config and shares the
    // auditor's prior, so a regression it records is not reported again.
    pool.get()
        .await
        .unwrap()
        .execute(
            "DELETE FROM model_metadata WHERE model = 'synthetic-unaliased'",
            &[],
        )
        .await
        .unwrap();
    let shared = StoreCoverageAudit::new(
        pool.clone(),
        {
            let config = config.clone();
            Arc::new(move || config.clone())
        },
        STORE_MACHINE.to_owned(),
        auditor.clone(),
    );
    assert!(shared.audit().await.is_ok());
    assert!(
        store_coverage_audit(&pool, &config, STORE_MACHINE, &auditor)
            .await
            .is_empty(),
        "the trait-bound audit recorded the regression in the shared prior"
    );
}

// A scripted host never invokes a provider or network. Record the exact catalog
// command, then return only the retained synthetic Python fixtures.
struct AgyFixtureHost {
    outcomes: Mutex<
        std::collections::VecDeque<
            Result<gobby_ai::host::CommandOutput, gobby_ai::host::CommandError>,
        >,
    >,
    calls: Mutex<Vec<(Vec<String>, Duration)>>,
}

impl gobby_ai::host::AiHost for AgyFixtureHost {
    fn send(
        &self,
        _: gobby_ai::host::HostRequest,
    ) -> BoxFut<'_, Result<gobby_ai::host::HostResponse, gobby_ai::host::TransportError>> {
        panic!("catalog replay has no HTTP requests")
    }

    fn run(
        &self,
        argv: &[&str],
        timeout: Duration,
    ) -> BoxFut<'_, Result<gobby_ai::host::CommandOutput, gobby_ai::host::CommandError>> {
        self.calls
            .lock()
            .unwrap()
            .push((argv.iter().map(|arg| (*arg).to_owned()).collect(), timeout));
        let outcome = self
            .outcomes
            .lock()
            .unwrap()
            .pop_front()
            .expect("scripted catalog command");
        Box::pin(async move { outcome })
    }

    fn which(&self, _: &str) -> Option<std::path::PathBuf> {
        None
    }

    fn jitter(&self, low: f64, _: f64) -> f64 {
        low
    }
}

fn agy_fixture_collector(
    host: Arc<dyn gobby_ai::host::AiHost>,
    support: gobby_ai::providers::version_gate::VersionEvidence,
    clock: DateTime<Utc>,
) -> Arc<dyn CapabilityCollector> {
    Arc::new(
        gobby_ai::providers::capabilities::collectors::agy::AgyCollector::new(
            host,
            Arc::new(move || {
                let support = support.clone();
                Box::pin(async move { support })
            }),
            Arc::new(move || clock),
        ),
    )
}

fn command_result(value: &Value) -> gobby_ai::host::CommandOutput {
    gobby_ai::host::CommandOutput {
        code: Some(i32::try_from(value["exit_code"].as_i64().unwrap()).unwrap()),
        stdout: value["stdout"].as_str().unwrap().into(),
        stderr: value["stderr"].as_str().unwrap().into(),
    }
}

async fn published_agy_models(pool: &Pool) -> Vec<Value> {
    pool.get().await.unwrap().query(
        "SELECT (to_jsonb(m) - 'provider' - 'generation')::text FROM provider_model_capabilities m WHERE provider='agy' ORDER BY canonical_model",
        &[],
    ).await.unwrap().iter().map(|row| serde_json::from_str(&row.get::<_,String>(0)).unwrap()).collect()
}

fn agy_coordinator(
    pool: Arc<Pool>,
    collector: Arc<dyn CapabilityCollector>,
    clock: DateTime<Utc>,
    at: Arc<Mutex<Duration>>,
) -> CapabilityCoordinator {
    CapabilityCoordinator::new(
        pool,
        BTreeMap::from([("agy".into(), collector)]),
        Arc::new(move || clock),
        Arc::new(move || *at.lock().unwrap()),
        None,
    )
}

#[tokio::test]
async fn agy_capability_collector_matches_python() {
    let Some(database) = tokio::task::spawn_blocking(isolated_database)
        .await
        .unwrap()
    else {
        return;
    };
    let pool = pool(database.url());
    let failure = vector("collector_agy_source_failure");
    let vector = vector("collector_agy_ok");
    let support = &vector["kwargs"]["support"];
    let support = gobby_ai::providers::version_gate::VersionEvidence {
        installed_version: Some(support["installed_version"].as_str().unwrap().into()),
        required_version: support["required_version"].as_str().unwrap().into(),
        supported: support["supported"].as_bool().unwrap(),
        reason: support["reason"].as_str().unwrap().into(),
        identity: None,
    };
    let observed: DateTime<Utc> = vector["kwargs"]["observed_at"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let good = command_result(&vector["kwargs"]["command"]["result"]);
    let live: Value = serde_json::from_str(&good.stdout).unwrap();
    let mut expected = vector["expect"]["result"]["snapshot"]["models"]
        .as_array()
        .unwrap()
        .clone();
    // Operator ruling removes the bundled model table, not the IDs and labels
    // seen in the command itself. Retain every other recorded field verbatim.
    let mut removed_context = 0;
    let mut removed_alias = 0;
    for model in &mut expected {
        if model["provenance"]["context_length"]["source_key"] == "bundled" {
            assert!(model["context_length"].as_i64().unwrap() > 0);
            model["context_length"] = Value::Null;
            model["provenance"]
                .as_object_mut()
                .unwrap()
                .remove("context_length")
                .unwrap();
            removed_context += 1;
        }
        if model["provenance"]["aliases"]["source_key"] == "bundled" {
            assert_eq!(model["aliases"], json!([]));
            model["provenance"]
                .as_object_mut()
                .unwrap()
                .remove("aliases")
                .unwrap();
            removed_alias += 1;
        }
    }
    assert_eq!(
        (removed_context, removed_alias),
        (3, 2),
        "exact ruled bundled-fact keys in recording"
    );
    let live_pairs: Vec<_> = live["command"]["data"]["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|model| json!([model["id"], model["label"]]))
        .collect();
    let expected_pairs: Vec<_> = expected
        .iter()
        .map(|model| json!([model["canonical_model"], model["display_name"]]))
        .collect();
    assert_eq!(
        expected_pairs, live_pairs,
        "no added or rewritten catalog IDs or labels"
    );
    expected.sort_by_key(|model| model["canonical_model"].as_str().unwrap().to_owned());
    let error = failure["kwargs"]["command"]["error"]["message"]
        .as_str()
        .unwrap()
        .to_owned();
    let host = Arc::new(AgyFixtureHost {
        outcomes: Mutex::new(
            [
                Ok(good),
                Err(gobby_ai::host::CommandError::Other(error)),
                Ok(gobby_ai::host::CommandOutput {
                    code: Some(0),
                    stdout:
                        json!({"status":"SUCCESS","command":{"name":"models","data":{"models":[]}}})
                            .to_string(),
                    stderr: String::new(),
                }),
            ]
            .into(),
        ),
        calls: Mutex::new(Vec::new()),
    });
    let at = Arc::new(Mutex::new(Duration::from_secs(100)));
    let service = agy_coordinator(
        pool.clone(),
        agy_fixture_collector(host.clone(), support, observed),
        observed,
        at.clone(),
    );
    assert!(service.refresh_provider("agy").await);
    let expected_argv: Vec<String> =
        serde_json::from_value(vector["expect"]["result"]["calls"][0]["run"].clone()).unwrap();
    assert_eq!(
        *host.calls.lock().unwrap(),
        [(expected_argv.clone(), Duration::from_secs(30))],
        "catalog only, exact synthetic argv"
    );
    assert_eq!(published_agy_models(&pool).await, expected);
    assert_eq!(
        source(&pool, "agy", "agy_models_cli").await,
        Some(json!({"state":"ok","attempts":1,"last_error":null}))
    );
    for (time, attempts) in [(160, 2), (220, 3)] {
        *at.lock().unwrap() = Duration::from_secs(time);
        assert!(service.refresh_provider("agy").await);
        assert_eq!(
            published_agy_models(&pool).await,
            expected,
            "failed collection keeps last-good"
        );
        assert_eq!(
            source(&pool, "agy", "agy_models_cli").await,
            Some(
                json!({"state":"stale","attempts":attempts,"last_error":"Provider capability refresh failed"})
            )
        );
    }
    assert_eq!(
        *host.calls.lock().unwrap(),
        vec![(expected_argv, Duration::from_secs(30)); 3]
    );
}

#[tokio::test]
async fn agy_capability_collector_unsupported_version_does_not_run() {
    let Some(database) = tokio::task::spawn_blocking(isolated_database)
        .await
        .unwrap()
    else {
        return;
    };
    let pool = pool(database.url());
    let host = Arc::new(AgyFixtureHost {
        outcomes: Mutex::new(std::collections::VecDeque::new()),
        calls: Mutex::new(Vec::new()),
    });
    let vector = vector("collector_agy_ok");
    let unsupported = gobby_ai::providers::version_gate::VersionEvidence {
        installed_version: Some("0.0.0".into()),
        required_version: vector["kwargs"]["support"]["required_version"]
            .as_str()
            .unwrap()
            .into(),
        supported: false,
        reason: "fixture version unsupported".into(),
        identity: None,
    };
    let observed: DateTime<Utc> = vector["kwargs"]["observed_at"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let service = agy_coordinator(
        pool.clone(),
        agy_fixture_collector(host.clone(), unsupported, observed),
        observed,
        Arc::new(Mutex::new(Duration::from_secs(280))),
    );
    assert!(service.refresh_provider("agy").await);
    assert_eq!(
        host.calls.lock().unwrap().len(),
        0,
        "unsupported version must not run the catalog command"
    );
    assert!(published_agy_models(&pool).await.is_empty());
    assert_eq!(
        source(&pool, "agy", "agy_models_cli").await,
        Some(
            json!({"state":"error","attempts":1,"last_error":"Provider capability refresh failed"})
        )
    );
}

type FixtureDocFetch = Arc<
    dyn Fn(String) -> BoxFut<'static, Result<String, gobby_ai::host::TransportError>> + Send + Sync,
>;

fn claude_fixture_fetch(case: &Value, calls: Arc<Mutex<Vec<String>>>) -> FixtureDocFetch {
    let documents: BTreeMap<String, Value> = case["expect"]["result"]["calls"]
        .as_array()
        .unwrap()
        .iter()
        .map(|call| {
            let key = call["fetch"].as_str().unwrap();
            (
                call["url"].as_str().unwrap().to_owned(),
                case["kwargs"]["documents"][key].clone(),
            )
        })
        .collect();
    Arc::new(move |url| {
        calls.lock().unwrap().push(url.clone());
        let document = documents.get(&url).expect("recorded public document URL");
        let result = document["result"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| {
                gobby_ai::host::TransportError::Other("fixture source unavailable".into())
            });
        Box::pin(async move { result })
    })
}

fn claude_expected_calls(case: &Value) -> Vec<String> {
    let mut urls: Vec<_> = case["expect"]["result"]["calls"]
        .as_array()
        .unwrap()
        .iter()
        .map(|call| call["url"].as_str().unwrap().to_owned())
        .collect();
    urls.sort();
    urls
}

fn claude_fixture_collector(
    fetch: FixtureDocFetch,
    clock: DateTime<Utc>,
) -> Arc<dyn CapabilityCollector> {
    Arc::new(
        gobby_ai::providers::capabilities::collectors::claude::ClaudeCollector::new(
            fetch,
            Arc::new(move || clock),
        ),
    )
}

fn claude_coordinator(
    pool: Arc<Pool>,
    collector: Arc<dyn CapabilityCollector>,
    observed: DateTime<Utc>,
) -> CapabilityCoordinator {
    CapabilityCoordinator::new(
        pool,
        BTreeMap::from([("claude".into(), collector)]),
        Arc::new(move || observed),
        Arc::new(|| Duration::from_secs(100)),
        None,
    )
}

async fn published_doc_models(pool: &Pool, provider: &str) -> Vec<Value> {
    pool.get().await.unwrap().query(
        "SELECT (to_jsonb(m) - 'provider' - 'generation')::text FROM provider_model_capabilities m WHERE provider=$1 ORDER BY canonical_model",
        &[&provider],
    ).await.unwrap().iter().map(|row| serde_json::from_str(&row.get::<_,String>(0)).unwrap()).collect()
}

#[tokio::test]
async fn claude_capability_collector_matches_python() {
    let Some(database) = tokio::task::spawn_blocking(isolated_database)
        .await
        .unwrap()
    else {
        return;
    };
    let pool = pool(database.url());
    let case = vector("collector_claude_ok");
    let observed: DateTime<Utc> = case["kwargs"]["observed_at"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let collector = claude_fixture_collector(claude_fixture_fetch(&case, calls.clone()), observed);
    let service = claude_coordinator(pool.clone(), collector, observed);
    assert!(service.refresh_provider("claude").await);
    let mut actual_calls = calls.lock().unwrap().clone();
    actual_calls.sort();
    assert_eq!(
        actual_calls,
        claude_expected_calls(&case),
        "exact public documentation fetches"
    );
    let snapshot = &case["expect"]["result"]["snapshot"];
    let mut expected = snapshot["models"].as_array().unwrap().clone();
    expected.sort_by_key(|model| model["canonical_model"].as_str().unwrap().to_owned());
    assert_eq!(
        published_doc_models(&pool, "claude").await,
        expected,
        "all documented model facts and their source precedence"
    );
    for declared in snapshot["sources"].as_array().unwrap() {
        let key = declared["source_key"].as_str().unwrap();
        assert_eq!(
            source(&pool, "claude", key).await,
            Some(json!({
                "state": declared["state"], "attempts": declared["attempts"], "last_error": declared["last_error"]
            }))
        );
    }
}

#[tokio::test]
async fn claude_capability_collector_required_fetch_failure() {
    let Some(database) = tokio::task::spawn_blocking(isolated_database)
        .await
        .unwrap()
    else {
        return;
    };
    let pool = pool(database.url());
    insert_model(&pool, "claude", "synthetic-last-good").await;
    let last_good = published_doc_models(&pool, "claude").await;
    let case = vector("collector_claude_source_failure");
    let observed: DateTime<Utc> = case["kwargs"]["observed_at"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let collector = claude_fixture_collector(claude_fixture_fetch(&case, calls.clone()), observed);
    let service = claude_coordinator(pool.clone(), collector, observed);
    assert!(service.refresh_provider("claude").await);
    let source_key = case["expect"]["result"]["raised"]["source_key"]
        .as_str()
        .unwrap();
    assert_eq!(
        source(&pool, "claude", source_key).await,
        Some(
            json!({"state":"stale","attempts":1,"last_error":"Provider capability refresh failed"})
        )
    );
    for call in case["expect"]["result"]["calls"].as_array().unwrap() {
        let key = call["fetch"].as_str().unwrap();
        if key != source_key {
            assert_eq!(
                source(&pool, "claude", key).await,
                None,
                "failure attributed only to its required source"
            );
        }
    }
    let mut actual_calls = calls.lock().unwrap().clone();
    actual_calls.sort();
    assert_eq!(actual_calls, claude_expected_calls(&case));
    assert_eq!(published_doc_models(&pool, "claude").await, last_good);
}

#[tokio::test]
async fn claude_capability_collector_required_parse_failure() {
    let mut case = vector("collector_claude_ok");
    let document = &mut case["kwargs"]["documents"]["models-overview"]["result"];
    assert!(document.as_str().unwrap().contains("## Compare models"));
    *document = json!("# Models overview\nNo comparison table.");
    let observed: DateTime<Utc> = case["kwargs"]["observed_at"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let collector = claude_fixture_collector(claude_fixture_fetch(&case, calls.clone()), observed);
    let failure = collector.collect().await.unwrap_err();
    assert_eq!(failure.source_key.as_deref(), Some("models-overview"));
    let mut actual_calls = calls.lock().unwrap().clone();
    actual_calls.sort();
    assert_eq!(actual_calls, claude_expected_calls(&case));
}

const CLAUDE_LATEST_OVERVIEW: &str =
    include_str!("../../../tests/contracts/fixtures/ai_1c/claude_latest_models.md");

async fn publish_claude_overview_fixture(pool: &Arc<Pool>, overview: &str) -> Vec<Value> {
    let mut case = vector("collector_claude_ok");
    case["kwargs"]["documents"]["models-overview"]["result"] = json!(overview);
    let observed: DateTime<Utc> = SEED_CLOCK.parse().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let collector = claude_fixture_collector(claude_fixture_fetch(&case, calls), observed);
    let service = claude_coordinator(pool.clone(), collector, observed);
    assert!(service.refresh_provider("claude").await);
    published_doc_models(pool, "claude").await
}

#[tokio::test]
async fn claude_capability_collector_reads_latest_models_heading() {
    let Some(database) = tokio::task::spawn_blocking(isolated_database)
        .await
        .unwrap()
    else {
        return;
    };
    let pool = pool(database.url());
    let models = publish_claude_overview_fixture(&pool, CLAUDE_LATEST_OVERVIEW).await;
    let ids: Vec<_> = models
        .iter()
        .map(|model| model["canonical_model"].as_str().unwrap())
        .collect();
    let case = vector("collector_claude_ok");
    let mut expected_ids: Vec<_> = case["expect"]["result"]["snapshot"]["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|model| model["canonical_model"].as_str().unwrap())
        .collect();
    expected_ids.sort_unstable();
    assert_eq!(
        ids, expected_ids,
        "Latest models table supplies the full catalog"
    );
}

#[tokio::test]
async fn claude_capability_collector_uses_documented_default_effort() {
    let Some(database) = tokio::task::spawn_blocking(isolated_database)
        .await
        .unwrap()
    else {
        return;
    };
    let pool = pool(database.url());
    // Keep the legacy heading here so this case isolates the new source row.
    let overview = CLAUDE_LATEST_OVERVIEW.replacen("## Latest models", "## Compare models", 1);
    let models = publish_claude_overview_fixture(&pool, &overview).await;
    let opus = models.iter().find(|model| {
        model["aliases"]
            .as_array()
            .unwrap()
            .iter()
            .any(|alias| alias == "opus")
    });
    assert_eq!(
        opus.map(|model| &model["default_effort"]),
        Some(&json!("medium"))
    );
    let opus = opus.unwrap();
    assert_eq!(
        opus["provenance"]["default_effort"],
        opus["provenance"]["context_length"]
    );
    assert_eq!(
        opus["provenance"]["default_effort"]["source_key"],
        "models-overview"
    );
    assert_eq!(
        opus["provenance"]["supported_efforts"]["source_key"],
        "effort-docs"
    );
}

fn droid_fixture_fetch(case: &Value, calls: Arc<Mutex<Vec<String>>>) -> FixtureDocFetch {
    let expected_url = case["expect"]["result"]["calls"][0]["url"]
        .as_str()
        .unwrap()
        .to_owned();
    let document = case["kwargs"]["document"]["result"]
        .as_str()
        .map(str::to_owned);
    Arc::new(move |url| {
        assert_eq!(url, expected_url, "recorded public documentation URL");
        calls.lock().unwrap().push(url);
        let document = document.clone();
        Box::pin(async move {
            document.ok_or_else(|| {
                gobby_ai::host::TransportError::Other("fixture source unavailable".into())
            })
        })
    })
}

fn droid_fixture_collector(
    fetch: FixtureDocFetch,
    clock: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>,
) -> Arc<dyn CapabilityCollector> {
    Arc::new(
        gobby_ai::providers::capabilities::collectors::droid::DroidCollector::new(fetch, clock),
    )
}

fn droid_coordinator(
    pool: Arc<Pool>,
    collector: Arc<dyn CapabilityCollector>,
    observed: DateTime<Utc>,
) -> CapabilityCoordinator {
    CapabilityCoordinator::new(
        pool,
        BTreeMap::from([("droid".into(), collector)]),
        Arc::new(move || observed),
        Arc::new(|| Duration::from_secs(100)),
        None,
    )
}

#[tokio::test]
async fn droid_capability_collector_matches_python() {
    let Some(database) = tokio::task::spawn_blocking(isolated_database)
        .await
        .unwrap()
    else {
        return;
    };
    let pool = pool(database.url());
    let case = vector("collector_droid_ok");
    let observed: DateTime<Utc> = case["kwargs"]["observed_at"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let collector = droid_fixture_collector(
        droid_fixture_fetch(&case, calls.clone()),
        Arc::new(move || observed),
    );
    let service = droid_coordinator(pool.clone(), collector, observed);
    assert!(service.refresh_provider("droid").await);
    let expected_url = case["expect"]["result"]["calls"][0]["url"]
        .as_str()
        .unwrap();
    assert_eq!(
        *calls.lock().unwrap(),
        [expected_url],
        "exact Droid public documentation fetch"
    );
    let snapshot = &case["expect"]["result"]["snapshot"];
    let mut expected = snapshot["models"].as_array().unwrap().clone();
    expected.sort_by_key(|model| model["canonical_model"].as_str().unwrap().to_owned());
    assert_eq!(published_doc_models(&pool, "droid").await, expected);
    let declared = &snapshot["sources"][0];
    let key = declared["source_key"].as_str().unwrap();
    assert_eq!(
        source(&pool, "droid", key).await,
        Some(json!({
            "state": declared["state"], "attempts": declared["attempts"], "last_error": declared["last_error"]
        }))
    );
}

#[tokio::test]
async fn droid_capability_collector_required_fetch_failure() {
    let Some(database) = tokio::task::spawn_blocking(isolated_database)
        .await
        .unwrap()
    else {
        return;
    };
    let pool = pool(database.url());
    insert_model(&pool, "droid", "synthetic-last-good").await;
    let previous = published_doc_models(&pool, "droid").await;
    let case = vector("collector_droid_source_failure");
    let observed: DateTime<Utc> = case["kwargs"]["observed_at"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let collector = droid_fixture_collector(
        droid_fixture_fetch(&case, calls.clone()),
        Arc::new(move || observed),
    );
    let expected_call = &case["expect"]["result"]["calls"][0];
    let key = expected_call["fetch"].as_str().unwrap();
    let error = collector.collect().await.unwrap_err();
    assert_eq!(
        error.source_key.as_deref(),
        Some(key),
        "required Droid fetch failure names its source"
    );
    let service = droid_coordinator(pool.clone(), collector, observed);
    assert!(service.refresh_provider("droid").await);
    assert_eq!(
        source(&pool, "droid", key).await,
        Some(json!({
            "state": "stale", "attempts": 1, "last_error": "Provider capability refresh failed"
        }))
    );
    assert_eq!(published_doc_models(&pool, "droid").await, previous);
    assert_eq!(
        *calls.lock().unwrap(),
        [expected_call["url"].as_str().unwrap(); 2]
    );
}

#[tokio::test]
async fn droid_capability_collector_required_parse_failure() {
    let mut case = vector("collector_droid_ok");
    let document = &mut case["kwargs"]["document"]["result"];
    let original = document.as_str().unwrap();
    assert_eq!(original.matches("| 2× |").count(), 1);
    *document = json!(original.replacen("| 2× |", "| malformed |", 1));
    let observed: DateTime<Utc> = case["kwargs"]["observed_at"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let collector = droid_fixture_collector(
        droid_fixture_fetch(&case, calls.clone()),
        Arc::new(move || observed),
    );
    let expected_call = &case["expect"]["result"]["calls"][0];
    let error = collector.collect().await.unwrap_err();
    assert_eq!(
        error.source_key.as_deref(),
        expected_call["fetch"].as_str(),
        "invalid multiplier names its source"
    );
    assert_eq!(
        *calls.lock().unwrap(),
        [expected_call["url"].as_str().unwrap()]
    );
}

#[tokio::test]
async fn droid_capability_collector_timestamps_before_fetch() {
    let case = vector("collector_droid_ok");
    let before: DateTime<Utc> = case["kwargs"]["observed_at"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let after = before + chrono::Duration::seconds(1);
    let trace = Arc::new(Mutex::new(Vec::new()));
    let fixture = droid_fixture_fetch(&case, Arc::new(Mutex::new(Vec::new())));
    let fetch = {
        let trace = trace.clone();
        Arc::new(move |url| {
            trace.lock().unwrap().push("fetch");
            fixture(url)
        })
    };
    let clock = {
        let trace = trace.clone();
        Arc::new(move || {
            let mut trace = trace.lock().unwrap();
            let observed = if trace.contains(&"fetch") {
                after
            } else {
                before
            };
            trace.push("clock");
            observed
        })
    };
    let collector = droid_fixture_collector(fetch, clock);
    let collection = collector.collect();
    assert!(trace.lock().unwrap().is_empty(), "capture on first poll");
    let outcome = collection.await;
    assert_eq!(
        *trace.lock().unwrap(),
        ["clock", "fetch"],
        "capture before invoking the fetch"
    );
    let models = outcome.unwrap();
    assert!(!models.is_empty());
    let before = before.to_rfc3339();
    for model in models {
        let facts = model.provenance.unwrap();
        assert!(!facts.is_empty());
        assert!(facts.values().all(|fact| fact.observed_at == before));
    }
}

type FixtureModelList = Arc<
    dyn Fn(usize, bool) -> BoxFut<'static, Result<Vec<Value>, gobby_ai::host::TransportError>>
        + Send
        + Sync,
>;
type FixtureModelCache = Arc<
    dyn Fn() -> BoxFut<'static, Result<BTreeMap<String, i32>, gobby_ai::host::TransportError>>
        + Send
        + Sync,
>;

#[derive(Debug, PartialEq, Eq)]
enum CodexCatalogCall {
    Clock,
    List { limit: usize, include_hidden: bool },
    Cache,
}

const CODEX_LIST_CALL: CodexCatalogCall = CodexCatalogCall::List {
    limit: 100,
    include_hidden: true,
};

fn codex_fixture_collector(
    case: &Value,
    calls: Arc<Mutex<Vec<CodexCatalogCall>>>,
    observed: DateTime<Utc>,
) -> Arc<dyn CapabilityCollector> {
    let models = case["kwargs"]["models"]["result"].as_array().cloned();
    let list: FixtureModelList = {
        let calls = calls.clone();
        Arc::new(move |limit, include_hidden| {
            calls.lock().unwrap().push(CodexCatalogCall::List {
                limit,
                include_hidden,
            });
            let models = models.clone();
            Box::pin(async move {
                models.ok_or_else(|| {
                    gobby_ai::host::TransportError::Other("fixture source unavailable".into())
                })
            })
        })
    };
    let cache_contexts: Option<BTreeMap<String, i32>> = case["kwargs"]["models_cache"]["result"]
        .as_object()
        .map(|cache| serde_json::from_value(json!(cache)).unwrap());
    let cache: FixtureModelCache = {
        let calls = calls.clone();
        Arc::new(move || {
            calls.lock().unwrap().push(CodexCatalogCall::Cache);
            let contexts = cache_contexts.clone();
            Box::pin(async move {
                contexts.ok_or_else(|| {
                    gobby_ai::host::TransportError::Other("fixture cache is not readable".into())
                })
            })
        })
    };
    let clock = Arc::new(move || {
        calls.lock().unwrap().push(CodexCatalogCall::Clock);
        observed
    });
    codex_fixture_adapter(list, cache, clock)
}

fn codex_fixture_adapter(
    list: FixtureModelList,
    cache: FixtureModelCache,
    clock: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>,
) -> Arc<dyn CapabilityCollector> {
    Arc::new(
        gobby_ai::providers::capabilities::collectors::codex::CodexCollector::new(
            list, cache, clock,
        ),
    )
}

fn codex_catalog_coordinator(
    pool: Arc<Pool>,
    collector: Arc<dyn CapabilityCollector>,
    observed: DateTime<Utc>,
) -> CapabilityCoordinator {
    CapabilityCoordinator::new(
        pool,
        BTreeMap::from([("codex".into(), collector)]),
        Arc::new(move || observed),
        Arc::new(|| Duration::from_secs(100)),
        None,
    )
}

#[tokio::test]
async fn codex_capability_collector_matches_python() {
    let Some(database) = tokio::task::spawn_blocking(isolated_database)
        .await
        .unwrap()
    else {
        return;
    };
    let pool = pool(database.url());
    let case = vector("collector_codex_ok");
    let observed: DateTime<Utc> = case["kwargs"]["observed_at"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let collector = codex_fixture_collector(&case, calls.clone(), observed);
    let service = codex_catalog_coordinator(pool.clone(), collector, observed);
    assert!(service.refresh_provider("codex").await);
    assert_eq!(
        *calls.lock().unwrap(),
        [
            CodexCatalogCall::Clock,
            CODEX_LIST_CALL,
            CodexCatalogCall::Cache
        ],
        "capture the clock, request the complete catalog, then load the optional cache"
    );
    let snapshot = &case["expect"]["result"]["snapshot"];
    let mut expected = snapshot["models"].as_array().unwrap().clone();
    expected.sort_by_key(|model| model["canonical_model"].as_str().unwrap().to_owned());
    assert_eq!(published_doc_models(&pool, "codex").await, expected);
    for recorded in snapshot["sources"].as_array().unwrap() {
        let key = recorded["source_key"].as_str().unwrap();
        let error = recorded["last_error"]
            .as_str()
            .map(|_| "Provider capability refresh failed");
        assert_eq!(
            source(&pool, "codex", key).await,
            Some(json!({
                "state": recorded["state"], "attempts": recorded["attempts"], "last_error": error
            })),
            "optional cache failure keeps live models and records a fixed diagnostic"
        );
    }
}

#[tokio::test]
async fn codex_capability_collector_required_list_failure() {
    let Some(database) = tokio::task::spawn_blocking(isolated_database)
        .await
        .unwrap()
    else {
        return;
    };
    let pool = pool(database.url());
    insert_model(&pool, "codex", "synthetic-last-good").await;
    let previous = published_doc_models(&pool, "codex").await;
    let case = vector("collector_codex_source_failure");
    let observed: DateTime<Utc> = case["kwargs"]["observed_at"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let collector = codex_fixture_collector(&case, calls.clone(), observed);
    let source_key = case["expect"]["result"]["raised"]["source_key"]
        .as_str()
        .unwrap();
    let failure = collector.collect().await.unwrap_err();
    assert_eq!(
        failure.source_key.as_deref(),
        Some(source_key),
        "required model/list failure names its source"
    );
    let service = codex_catalog_coordinator(pool.clone(), collector, observed);
    assert!(service.refresh_provider("codex").await);
    assert_eq!(
        source(&pool, "codex", source_key).await,
        Some(json!({
            "state": "stale", "attempts": 1, "last_error": "Provider capability refresh failed"
        }))
    );
    assert_eq!(source(&pool, "codex", "models-cache").await, None);
    assert_eq!(published_doc_models(&pool, "codex").await, previous);
    assert_eq!(
        *calls.lock().unwrap(),
        [
            CodexCatalogCall::Clock,
            CODEX_LIST_CALL,
            CodexCatalogCall::Clock,
            CODEX_LIST_CALL
        ]
    );
}

async fn codex_source_timestamps(key: &str) -> Option<(bool, Option<bool>)> {
    let database = tokio::task::spawn_blocking(isolated_database)
        .await
        .unwrap()?;
    let pool = pool(database.url());
    let case = vector("collector_codex_ok");
    let observed_at = case["kwargs"]["observed_at"].as_str().unwrap();
    let observed: DateTime<Utc> = observed_at.parse().unwrap();
    let collector = codex_fixture_collector(&case, Arc::default(), observed);
    let service = codex_catalog_coordinator(pool.clone(), collector, observed);
    assert!(service.refresh_provider("codex").await);
    let row = pool
        .get()
        .await
        .unwrap()
        .query_one(
            "SELECT last_attempt_at = $2::text::timestamptz, last_success_at = $2::text::timestamptz
             FROM provider_capability_refresh_state WHERE provider = 'codex' AND source_key = $1",
            &[&key, &observed_at],
        )
        .await
        .unwrap();
    Some((row.get(0), row.get(1)))
}

#[tokio::test]
async fn codex_capability_collector_stamps_required_source_at_observation() {
    let Some(timestamps) = codex_source_timestamps("app-server-model-list").await else {
        return;
    };
    assert_eq!(
        timestamps,
        (true, Some(true)),
        "list attempt and success must use the collection observation"
    );
}

#[tokio::test]
async fn codex_capability_collector_stamps_cache_error_at_observation() {
    let Some(timestamps) = codex_source_timestamps("models-cache").await else {
        return;
    };
    assert_eq!(
        timestamps,
        (true, None),
        "failed cache attempt must use the collection observation and have no success timestamp"
    );
}

type GrokFixture<T> =
    Arc<dyn Fn() -> BoxFut<'static, Result<T, gobby_ai::host::TransportError>> + Send + Sync>;
type GrokFixtureStop = Arc<dyn Fn() -> BoxFut<'static, ()> + Send + Sync>;

#[derive(Debug, PartialEq, Eq)]
enum GrokCatalogCall {
    Clock,
    CreateSession,
    Stop,
    Cache,
}

fn grok_fixture_collector(
    session: Option<Value>,
    cache: Option<Vec<Value>>,
    calls: Arc<Mutex<Vec<GrokCatalogCall>>>,
    observed: DateTime<Utc>,
) -> Arc<dyn CapabilityCollector> {
    let create_session: GrokFixture<Value> = {
        let calls = calls.clone();
        Arc::new(move || {
            calls.lock().unwrap().push(GrokCatalogCall::CreateSession);
            let session = session.clone();
            Box::pin(async move {
                session.ok_or_else(|| {
                    gobby_ai::host::TransportError::Other("fixture source unavailable".into())
                })
            })
        })
    };
    let stop: GrokFixtureStop = {
        let calls = calls.clone();
        Arc::new(move || {
            let calls = calls.clone();
            Box::pin(async move {
                calls.lock().unwrap().push(GrokCatalogCall::Stop);
            })
        })
    };
    let cache: GrokFixture<Vec<Value>> = {
        let calls = calls.clone();
        Arc::new(move || {
            calls.lock().unwrap().push(GrokCatalogCall::Cache);
            let cache = cache.clone();
            Box::pin(async move {
                cache.ok_or_else(|| {
                    gobby_ai::host::TransportError::Other("fixture cache is not readable".into())
                })
            })
        })
    };
    let clock = Arc::new(move || {
        calls.lock().unwrap().push(GrokCatalogCall::Clock);
        observed
    });
    grok_fixture_adapter(create_session, stop, cache, clock)
}

fn grok_fixture_adapter(
    create_session: GrokFixture<Value>,
    stop: GrokFixtureStop,
    cache: GrokFixture<Vec<Value>>,
    clock: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>,
) -> Arc<dyn CapabilityCollector> {
    Arc::new(
        gobby_ai::providers::capabilities::collectors::grok::GrokCollector::new(
            create_session,
            stop,
            cache,
            clock,
        ),
    )
}

fn grok_catalog_coordinator(
    pool: Arc<Pool>,
    collector: Arc<dyn CapabilityCollector>,
    observed: DateTime<Utc>,
) -> CapabilityCoordinator {
    CapabilityCoordinator::new(
        pool,
        BTreeMap::from([("grok".into(), collector)]),
        Arc::new(move || observed),
        Arc::new(|| Duration::from_secs(100)),
        None,
    )
}

#[tokio::test]
async fn grok_capability_collector_matches_python() {
    let Some(database) = tokio::task::spawn_blocking(isolated_database)
        .await
        .unwrap()
    else {
        return;
    };
    let pool = pool(database.url());
    let case = vector("collector_grok_ok");
    let observed: DateTime<Utc> = case["kwargs"]["observed_at"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let models: Vec<_> = case["kwargs"]["models"]["result"]
        .as_array()
        .unwrap()
        .iter()
        .map(|model| {
            json!({
                "modelId": model["value"],
                "name": model["label"],
                "_meta": {"totalContextTokens": model["context_length"]},
            })
        })
        .collect();
    let session = json!({
        "models": {"availableModels": models},
        "_meta": {"modelState": {"availableModels": [{"modelId": "synthetic-decoy"}]}},
    });
    let mut cache = case["kwargs"]["models_cache"]["result"]
        .as_array()
        .unwrap()
        .clone();
    cache.push(json!({"value": models[0]["modelId"], "context_length": 1024}));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let collector = grok_fixture_collector(Some(session), Some(cache), calls.clone(), observed);
    let service = grok_catalog_coordinator(pool.clone(), collector, observed);
    assert!(service.refresh_provider("grok").await);
    assert_eq!(
        *calls.lock().unwrap(),
        [
            GrokCatalogCall::Clock,
            GrokCatalogCall::CreateSession,
            GrokCatalogCall::Stop,
            GrokCatalogCall::Cache,
        ],
    );
    let snapshot = &case["expect"]["result"]["snapshot"];
    let mut expected = snapshot["models"].as_array().unwrap().clone();
    expected.sort_by_key(|model| model["canonical_model"].as_str().unwrap().to_owned());
    assert_eq!(published_doc_models(&pool, "grok").await, expected);
    for recorded in snapshot["sources"].as_array().unwrap() {
        let key = recorded["source_key"].as_str().unwrap();
        assert_eq!(
            source(&pool, "grok", key).await,
            Some(json!({
                "state": recorded["state"],
                "attempts": recorded["attempts"],
                "last_error": recorded["last_error"],
            })),
        );
    }
}

#[tokio::test]
async fn grok_capability_collector_required_discovery_failure() {
    let Some(database) = tokio::task::spawn_blocking(isolated_database)
        .await
        .unwrap()
    else {
        return;
    };
    let pool = pool(database.url());
    insert_model(&pool, "grok", "synthetic-last-good").await;
    let previous = published_doc_models(&pool, "grok").await;
    let case = vector("collector_grok_source_failure");
    let observed: DateTime<Utc> = case["kwargs"]["observed_at"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let cache = case["kwargs"]["models_cache"]["result"].as_array().cloned();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let collector = grok_fixture_collector(None, cache, calls.clone(), observed);
    let key = case["expect"]["result"]["raised"]["source_key"]
        .as_str()
        .unwrap();
    assert_eq!(
        collector.collect().await.unwrap_err().source_key.as_deref(),
        Some(key)
    );
    let service = grok_catalog_coordinator(pool.clone(), collector, observed);
    assert!(service.refresh_provider("grok").await);
    assert_eq!(
        *calls.lock().unwrap(),
        [
            GrokCatalogCall::Clock,
            GrokCatalogCall::CreateSession,
            GrokCatalogCall::Stop,
            GrokCatalogCall::Clock,
            GrokCatalogCall::CreateSession,
            GrokCatalogCall::Stop,
        ],
    );
    assert_eq!(published_doc_models(&pool, "grok").await, previous);
    assert_eq!(
        source(&pool, "grok", key).await,
        Some(
            json!({"state": "stale", "attempts": 1, "last_error": "Provider capability refresh failed"})
        ),
    );
    assert_eq!(source(&pool, "grok", "models-cache").await, None);
    assert_eq!(source(&pool, "grok", "xai-reasoning-docs").await, None);
}

#[tokio::test]
async fn grok_capability_collector_uses_metadata_fallback_and_documented_effort() {
    let Some(database) = tokio::task::spawn_blocking(isolated_database)
        .await
        .unwrap()
    else {
        return;
    };
    let pool = pool(database.url());
    let observed: DateTime<Utc> = SEED_CLOCK.parse().unwrap();
    let session = json!({
        "models": {"availableModels": []},
        "_meta": {"modelState": {"availableModels": [{"modelId": "grok-4.7"}]}},
    });
    let collector = grok_fixture_collector(Some(session), None, Arc::default(), observed);
    let service = grok_catalog_coordinator(pool.clone(), collector, observed);
    assert!(service.refresh_provider("grok").await);
    assert_eq!(model_names(&pool, "grok").await, ["grok-4.7"]);
    let models = published_doc_models(&pool, "grok").await;
    let model = &models[0];
    assert_eq!(model["display_name"], "grok-4.7");
    assert_eq!(model["reasoning"], "known");
    assert_eq!(
        model["supported_efforts"],
        json!(["low", "medium", "high", "xhigh"])
    );
    assert_eq!(model["default_effort"], "high");
    for fact in ["reasoning", "supported_efforts", "default_effort"] {
        assert_eq!(
            model["provenance"][fact],
            json!({
                "source_key": "xai-reasoning-docs",
                "source_url": "https://docs.x.ai/developers/model-capabilities/text/reasoning",
                "observed_at": SEED_CLOCK,
            }),
        );
    }
    assert_eq!(
        source(&pool, "grok", "models-cache").await,
        Some(
            json!({"state": "error", "attempts": 1, "last_error": "Provider capability refresh failed"})
        ),
    );
}

#[tokio::test]
async fn grok_catalog_parser_rejects_truthy_non_array_primary() {
    let Some(database) = tokio::task::spawn_blocking(isolated_database)
        .await
        .unwrap()
    else {
        return;
    };
    let pool = pool(database.url());
    insert_model(&pool, "grok", "synthetic-last-good").await;
    let observed = SEED_CLOCK.parse().unwrap();
    let session = json!({
        "models": {"availableModels": {"unexpected": "object"}},
        "_meta": {"modelState": {"availableModels": [{"modelId": "synthetic-fallback"}]}},
    });
    let calls = Arc::new(Mutex::new(Vec::new()));
    let collector =
        grok_fixture_collector(Some(session), Some(Vec::new()), calls.clone(), observed);
    let service = grok_catalog_coordinator(pool.clone(), collector, observed);
    assert!(service.refresh_provider("grok").await);
    assert_eq!(model_names(&pool, "grok").await, ["synthetic-last-good"]);
    assert_eq!(
        *calls.lock().unwrap(),
        [
            GrokCatalogCall::Clock,
            GrokCatalogCall::CreateSession,
            GrokCatalogCall::Stop,
        ],
    );
    assert_eq!(
        source(&pool, "grok", "local-model-discovery").await,
        Some(
            json!({"state": "stale", "attempts": 1, "last_error": "Provider capability refresh failed"})
        ),
    );
}

#[tokio::test]
async fn grok_catalog_parser_coerces_truthy_id_before_aliases() {
    let Some(database) = tokio::task::spawn_blocking(isolated_database)
        .await
        .unwrap()
    else {
        return;
    };
    let pool = pool(database.url());
    let observed = SEED_CLOCK.parse().unwrap();
    let session = json!({
        "models": {"availableModels": [
            {"modelId": 7001, "id": "synthetic-lower-precedence", "name": "Numeric ID"},
            {"modelId": false, "id": "synthetic-fallback"},
        ]},
    });
    let collector =
        grok_fixture_collector(Some(session), Some(Vec::new()), Arc::default(), observed);
    let service = grok_catalog_coordinator(pool.clone(), collector, observed);
    assert!(service.refresh_provider("grok").await);
    assert_eq!(
        model_names(&pool, "grok").await,
        ["7001", "synthetic-fallback"]
    );
    let models = published_doc_models(&pool, "grok").await;
    assert_eq!(models[0]["display_name"], "Numeric ID");
    assert_eq!(models[1]["display_name"], "synthetic-fallback");
}

type MetadataAliases = BTreeMap<(String, String), String>;

fn context_window_fixture_adapter<'a>(
    pool: &'a Pool,
    aliases: &'a MetadataAliases,
    provider: &'a str,
    model: &'a str,
) -> BoxFut<'a, Option<i32>> {
    Box::pin(gobby_ai::providers::capabilities::resolve_context_window(
        pool, aliases, provider, model,
    ))
}

async fn insert_context_metadata(pool: &Pool, model: &str, context_length: i32) {
    pool.get()
        .await
        .unwrap()
        .execute(
            "INSERT INTO model_metadata (model, context_length) VALUES ($1, $2)",
            &[&model, &context_length],
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn context_window_reader_prefers_provider_matrix_alias() {
    let Some(database) = tokio::task::spawn_blocking(isolated_database)
        .await
        .unwrap()
    else {
        return;
    };
    let pool = pool(database.url());
    pool.get()
        .await
        .unwrap()
        .execute(
            "INSERT INTO provider_model_capabilities
             (provider, canonical_model, display_name, aliases, context_length, generation, provenance)
             VALUES ('claude', 'synthetic-canonical', 'Synthetic', '[\"synthetic-short\"]', 512000, 1, '{}'),
                    ('grok', 'synthetic-short', 'Other provider', '[]', 64000, 1, '{}')",
            &[],
        )
        .await
        .unwrap();
    insert_context_metadata(&pool, "synthetic-short", 128000).await;
    let aliases = MetadataAliases::new();
    assert_eq!(
        context_window_fixture_adapter(&pool, &aliases, "claude", "synthetic-short").await,
        Some(512000),
    );
    assert_eq!(
        context_window_fixture_adapter(&pool, &aliases, "claude", "synthetic-canonical").await,
        Some(512000),
    );
}

#[tokio::test]
async fn context_window_reader_prefers_normalized_exact_metadata() {
    let Some(database) = tokio::task::spawn_blocking(isolated_database)
        .await
        .unwrap()
    else {
        return;
    };
    let pool = pool(database.url());
    let model = "endpoint:fast/anthropic/synthetic-exact";
    insert_model(&pool, "claude", model).await;
    insert_context_metadata(&pool, "synthetic-exact", 160000).await;
    insert_context_metadata(&pool, "synthetic-alias-target", 320000).await;
    let aliases = MetadataAliases::from([(
        ("claude".into(), model.into()),
        "anthropic/synthetic-alias-target".into(),
    )]);
    assert_eq!(
        context_window_fixture_adapter(&pool, &aliases, "claude", model).await,
        Some(160000),
    );
}

#[tokio::test]
async fn context_window_reader_uses_provider_scoped_metadata_alias() {
    let Some(database) = tokio::task::spawn_blocking(isolated_database)
        .await
        .unwrap()
    else {
        return;
    };
    let pool = pool(database.url());
    insert_context_metadata(&pool, "SYNTHETIC-ALIAS", 0).await;
    insert_context_metadata(&pool, "synthetic-aliased-target", 256000).await;
    let aliases = MetadataAliases::from([(
        ("claude".into(), "synthetic-alias".into()),
        "anthropic/synthetic-aliased-target".into(),
    )]);
    let model = " SYNTHETIC-ALIAS ";
    assert_eq!(
        context_window_fixture_adapter(&pool, &aliases, "claude", model).await,
        Some(256000),
    );
    assert_eq!(
        context_window_fixture_adapter(&pool, &aliases, "codex", model).await,
        None,
    );
    assert_eq!(
        context_window_fixture_adapter(&pool, &aliases, "claude", "synthetic-unknown").await,
        None,
    );
}

#[tokio::test]
async fn context_window_reader_casefolds_sharp_s_in_alias_provider() {
    let Some(database) = tokio::task::spawn_blocking(isolated_database)
        .await
        .unwrap()
    else {
        return;
    };
    let pool = pool(database.url());
    insert_context_metadata(&pool, "synthetic-aliased-target", 256000).await;
    let aliases = MetadataAliases::from([(
        ("strasse".into(), "synthetic-alias".into()),
        "anthropic/synthetic-aliased-target".into(),
    )]);
    let window =
        context_window_fixture_adapter(&pool, &aliases, " Straße ", "synthetic-alias").await;
    assert_eq!(window, Some(256000));
}

#[tokio::test]
async fn context_window_reader_casefolds_final_sigma_in_alias_model() {
    let Some(database) = tokio::task::spawn_blocking(isolated_database)
        .await
        .unwrap()
    else {
        return;
    };
    let pool = pool(database.url());
    insert_context_metadata(&pool, "synthetic-aliased-target", 256000).await;
    let aliases = MetadataAliases::from([(
        ("claude".into(), "synthetic-σ".into()),
        "anthropic/synthetic-aliased-target".into(),
    )]);
    let window = context_window_fixture_adapter(&pool, &aliases, "claude", " synthetic-ς ").await;
    assert_eq!(window, Some(256000));
}
