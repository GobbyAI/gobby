//! Dream runs bound to a live family context: stored-vector evidence and store reconciliation.

use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    extract::Path,
    http::StatusCode,
    routing::{get, post},
};
use gobby_core::{
    config::EmbeddingConfig,
    embedding_generation::{
        CapturedEmbeddingConfig, EmbeddingGenerationSnapshot, EmbeddingGenerationState,
        EmbeddingServingSlot, ProjectionSourceKind, serving_binding,
    },
    family::{
        ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, FramePublisher,
        LeaseState, PublishRefused, config_channel,
    },
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    schema::{SchemaRunner, schema_identity},
    write_fence::WriteFence,
};
use gobby_memory::dream::{
    DreamPlanner, DreamPlannerRequest, DreamRunRequest, DreamServiceConfig, DreamServiceError,
    MemoryDreamService,
};
use gobby_test_support::{
    database::{RunDatabase, start_migrated_run_database},
    hub_guard::{check_test_hub, database_url_for_tests},
};
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::watch, task::JoinHandle};
use uuid::Uuid;

const PROJECT: Uuid = Uuid::from_u128(0x5d0c1f0a_7a51_4a3e_9d10_000000000001);
const OLDER: &str = "5d0c1f0a-7a51-4a3e-9d10-0000000000a1";
const NEWER: &str = "5d0c1f0a-7a51-4a3e-9d10-0000000000a2";
const BUDGET: Duration = Duration::from_secs(80);

/// The two memories share no words, so only their vectors can relate them.
const FIXTURE: &str = r#"
INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret) VALUES
  ('dream-runs-fixture', 1, 'fixture');
INSERT INTO projects (id, name) VALUES
  ('5d0c1f0a-7a51-4a3e-9d10-000000000001', 'dream runs');
INSERT INTO memories (id, project_id, content, created_at, updated_at, tags) VALUES
  ('5d0c1f0a-7a51-4a3e-9d10-0000000000a1', '5d0c1f0a-7a51-4a3e-9d10-000000000001',
   'quartz lanterns hum', '2025-01-01 00:00:00+00', '2025-01-01 00:00:00+00', '[]'),
  ('5d0c1f0a-7a51-4a3e-9d10-0000000000a2', '5d0c1f0a-7a51-4a3e-9d10-000000000001',
   'violet anchors drift', '2025-01-02 00:00:00+00', '2025-01-02 00:00:00+00', '[]');
INSERT INTO prompts (id, name, content, variables, scope) VALUES
  (gen_random_uuid(), 'fixture/dream-runs', '{{ candidates }}', '{}', 'global');
"#;

/// Hides the memories table in the same commit that marks a run reverted.
const BREAK_AFTER_REVERT: &str = r#"
CREATE FUNCTION hide_memories() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER AS $$
BEGIN
  ALTER TABLE memories RENAME TO hidden_memories;
  RETURN NEW;
END $$;
CREATE TRIGGER hide_memories AFTER UPDATE ON memory_dream_runs
  FOR EACH ROW WHEN (NEW.status = 'reverted') EXECUTE FUNCTION hide_memories();
"#;

struct NoPublisher;

impl FramePublisher for NoPublisher {
    fn publish_frames(&self, _: &Value, _: Vec<String>) -> Result<(), PublishRefused> {
        Err(PublishRefused)
    }
}

/// The ways a daemon loses its write authority.
#[derive(Clone, Copy, Debug)]
enum LeaseLoss {
    Superseded,
    Revoked,
    /// Revoked, then the same pool takes the next lease, as a daemon that is active again does.
    Rebound,
}

const DEPLOYMENT: &str = "dream-runs-fixture";

async fn supersede(url: String) {
    tokio::task::spawn_blocking(move || {
        connect_readwrite_without_grant(&url)
            .expect("open private database")
            .batch_execute("UPDATE deployment_runtime SET fencing_epoch = 2")
            .expect("supersede the lease");
    })
    .await
    .expect("join lease change");
}

impl LeaseLoss {
    async fn strike(self, pool: &Pool, url: String) {
        match self {
            Self::Revoked => pool.revoke_fence(),
            Self::Superseded => supersede(url).await,
            Self::Rebound => {
                pool.revoke_fence();
                supersede(url).await;
                pool.rebind_fence(WriteFence::new(DEPLOYMENT, 2));
            }
        }
    }
}

/// A lease loss with the pool and private database it applies to.
type Strike = (LeaseLoss, Arc<Pool>, String);

/// Proposes `action` for the older memory and keeps the newer one, unless `both` is set.
#[derive(Clone)]
struct Planner {
    action: &'static str,
    both: Arc<AtomicBool>,
    prompts: Arc<Mutex<Vec<Value>>>,
    /// Takes the lease away while the planner is answering.
    loss: Arc<Mutex<Option<Strike>>>,
}

impl DreamPlanner for Planner {
    async fn generate(&self, request: DreamPlannerRequest) -> Result<Value, String> {
        let candidates: Vec<Value> =
            serde_json::from_str(&request.prompt).map_err(|error| error.to_string())?;
        self.prompts
            .lock()
            .expect("lock planner prompts")
            .extend(candidates.iter().cloned());
        let loss = self.loss.lock().expect("lock lease loss").take();
        if let Some((loss, pool, url)) = loss {
            loss.strike(&pool, url).await;
        }
        let both = self.both.load(Ordering::Relaxed);
        Ok(json!({
            "summary": "fixture narrative",
            "actions": candidates.iter().map(|candidate| json!({
                "memory_id": candidate["id"],
                "action": if both || candidate["id"] == OLDER { self.action } else { "keep" },
                "confidence": 0.95,
                "reason": "fixture evidence"
            })).collect::<Vec<_>>()
        }))
    }
}

#[derive(Default)]
struct Requests {
    /// The collection of each similarity search.
    searches: Mutex<Vec<String>>,
    /// The committed status of the newest run when each reconcile listed the stored points.
    reconciles: Mutex<Vec<String>>,
    fail_reconcile: AtomicBool,
}

impl Requests {
    fn searches(&self) -> Vec<String> {
        self.searches.lock().expect("read searches").clone()
    }

    fn reconciles(&self) -> Vec<String> {
        self.reconciles.lock().expect("read reconciles").clone()
    }
}

struct Fixture {
    service: Arc<MemoryDreamService<Planner>>,
    planner: Planner,
    requests: Arc<Requests>,
    context: FamilyContext,
    pool: Arc<Pool>,
    settings: Value,
    _lease: watch::Sender<LeaseState>,
    server: JoinHandle<()>,
    db: RunDatabase,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn database(extra_sql: &'static str) -> RunDatabase {
    tokio::task::spawn_blocking(move || {
        let url = database_url_for_tests().expect("set isolated test hub URL");
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
            .expect("use isolated test hub");
        let identity = schema_identity();
        let db = start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut connection = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut connection, "public")?.apply()?;
                Ok(())
            },
        )
        .expect("clone migrated database");
        connect_readwrite_without_grant(db.url())
            .expect("open private database")
            .batch_execute(&format!("{FIXTURE}{extra_sql}"))
            .expect("seed dream run fixture");
        db
    })
    .await
    .expect("prepare dream run database")
}

async fn newest_run_status(pool: &Pool) -> String {
    pool.get()
        .await
        .expect("open a reader")
        .query_one(
            "SELECT status FROM memory_dream_runs ORDER BY updated_at DESC, id LIMIT 1",
            &[],
        )
        .await
        .expect("read the newest run")
        .get(0)
}

/// Serves embeddings and a vector store in which the newer memory is always the best match.
async fn vector_server(pool: Arc<Pool>, requests: Arc<Requests>) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind private vector server");
    let base = format!("http://{}", listener.local_addr().expect("server address"));
    let searched = Arc::clone(&requests);
    let app = Router::new()
        .route(
            "/v1/embeddings",
            post(|| async { Json(json!({"data": [{"index": 0, "embedding": [1.0, 0.0, 0.0]}]})) }),
        )
        .route(
            "/collections/{collection}",
            get(|| async {
                Json(json!({"result": {"config": {"params": {
                    "vectors": {"size": 3, "distance": "Cosine"}
                }}}}))
            }),
        )
        .route(
            "/collections/{collection}/points",
            post(|Json(body): Json<Value>| async move {
                let points: Vec<_> = body["ids"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|id| json!({"id": id, "vector": [1.0, 0.0, 0.0]}))
                    .collect();
                Json(json!({"result": points}))
            })
            .put(|| async { Json(json!({"result": {"status": "completed"}})) }),
        )
        .route(
            "/collections/{collection}/points/search",
            post(move |Path(collection): Path<String>| {
                let requests = Arc::clone(&searched);
                async move {
                    requests
                        .searches
                        .lock()
                        .expect("record search")
                        .push(collection);
                    Json(json!({"result": [{"id": NEWER, "score": 0.9, "payload": {}}]}))
                }
            }),
        )
        .route(
            "/collections/{collection}/points/scroll",
            post(move || {
                let requests = Arc::clone(&requests);
                let pool = Arc::clone(&pool);
                async move {
                    let status = newest_run_status(&pool).await;
                    requests
                        .reconciles
                        .lock()
                        .expect("record reconcile")
                        .push(status);
                    if requests.fail_reconcile.load(Ordering::Relaxed) {
                        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({})));
                    }
                    let points = json!([{"id": OLDER}, {"id": NEWER}]);
                    (
                        StatusCode::OK,
                        Json(json!({"result": {"points": points, "next_page_offset": null}})),
                    )
                }
            }),
        )
        .fallback(|| async { Json(json!({"result": {"status": "completed"}})) });
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve private vectors");
    });
    (base, server)
}

fn epoch(revision: i64, settings: &Value) -> ConfigEpoch {
    ConfigEpoch {
        revision,
        active_values: Arc::new(settings.as_object().expect("fixture settings").clone()),
    }
}

impl Fixture {
    async fn new(action: &'static str, dream: Value) -> Self {
        Self::with_sql(action, dream, "").await
    }

    async fn with_sql(action: &'static str, dream: Value, extra_sql: &'static str) -> Self {
        let db = database(extra_sql).await;
        let pool = Arc::new(
            Pool::build(
                db.url(),
                PoolSettings {
                    max_size: 6,
                    application_name: "gobby-gdaemon-memory-dream-runs-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )
            .expect("build private pool")
            .with_fence(WriteFence::new(DEPLOYMENT, 1)),
        );
        let requests = Arc::new(Requests::default());
        let (base, server) = vector_server(Arc::clone(&pool), Arc::clone(&requests)).await;
        let api_base = format!("{base}/v1");
        let mut settings = json!({
            "databases.qdrant.url": base,
            "ai.embeddings.api_base": api_base,
            "ai.embeddings.model": "dream-fixture",
            "ai.embeddings.dim": 3,
            "memory.dream.prompt_path": "fixture/dream-runs",
        });
        for (key, value) in dream.as_object().expect("dream settings") {
            settings[key] = value.clone();
        }
        let snapshot = EmbeddingGenerationSnapshot::read(&pool)
            .await
            .expect("read isolated generation");
        let binding = serving_binding(
            &snapshot,
            CapturedEmbeddingConfig {
                config: EmbeddingConfig {
                    api_base,
                    model: "dream-fixture".into(),
                    api_key: None,
                    query_prefix: None,
                    timeout_seconds: BUDGET.as_secs(),
                },
                dim: 3,
                revision: snapshot.revision,
            },
            0,
        )
        .expect("bind isolated vector collection");
        let mut extensions = Extensions::new();
        extensions.insert(gobby_memory::graph::MaintenanceCoordination::default());
        extensions.insert_shared(Arc::new(EmbeddingServingSlot::default()));
        let (config_publisher, config) = config_channel(epoch(snapshot.revision, &settings));
        let (lease, lease_state) = watch::channel(LeaseState::Active);
        let context = FamilyContext::new(ContextParts {
            publisher: Arc::new(NoPublisher),
            backend: None,
            lease: Some(lease_state),
            budget: None,
            serve_pool: Some(Arc::clone(&pool)),
            config,
            home: PathBuf::new(),
            degraded: DegradedServices::default(),
            config_publisher,
            startup: None,
            extensions,
        });
        let planner = Planner {
            action,
            both: Arc::default(),
            prompts: Arc::default(),
            loss: Arc::default(),
        };
        let service = dream_service(&pool, &planner, &context);
        let fixture = Self {
            service,
            planner,
            requests,
            context,
            pool,
            settings,
            _lease: lease,
            server,
            db,
        };
        fixture.serve(binding).await;
        fixture
    }

    /// Makes `binding` the serving generation, as a finished rebuild does.
    async fn serve(&self, binding: gobby_core::embedding_generation::EmbeddingServingBinding) {
        let slot = gobby_memory::serve_handles::serving_slot(&self.context).expect("serving slot");
        let lease = Arc::new(
            EmbeddingGenerationState::new(Arc::clone(&self.pool)).prepare_serving_lease(
                Uuid::from_u128(0x5d0c1f0a_7a51_4a3e_9d10_0000000000ff),
                &binding,
                BUDGET,
                0,
            ),
        );
        let capture = slot.begin_retarget(&binding).expect("begin retarget");
        lease.activate().await.expect("activate serving lease");
        slot.publish_retarget(capture, binding, lease)
            .expect("publish serving target");
    }

    async fn publish(&mut self, key: &str, value: Value) {
        self.settings[key] = value;
        let next = epoch(self.context.config_epoch().revision + 1, &self.settings);
        self.context
            .config_publisher()
            .reload(|| async { Ok::<_, ()>(next) })
            .await
            .expect("publish fixture settings");
    }

    /// The related memories the planner saw for the older memory, one entry per prompt.
    fn related(&self) -> Vec<Value> {
        self.planner
            .prompts
            .lock()
            .expect("read planner prompts")
            .iter()
            .filter(|candidate| candidate["id"] == OLDER)
            .map(|candidate| {
                let related = candidate["related_newer_memories"].as_array();
                related
                    .into_iter()
                    .flatten()
                    .map(|memory| json!([memory["id"], memory["matched_via"]]))
                    .collect()
            })
            .collect()
    }

    async fn hidden(&self) -> i64 {
        self.pool
            .get()
            .await
            .expect("open a reader")
            .query_one(
                "SELECT count(*) FROM memories WHERE deleted_at IS NOT NULL",
                &[],
            )
            .await
            .expect("count the hidden memories")
            .get(0)
    }

    async fn older_is_hidden(&self) -> bool {
        self.pool
            .get()
            .await
            .expect("open a reader")
            .query_one(
                "SELECT deleted_at IS NOT NULL FROM memories WHERE id = $1::text::uuid",
                &[&OLDER],
            )
            .await
            .expect("read the older memory")
            .get(0)
    }
}

fn dream_service(
    pool: &Arc<Pool>,
    planner: &Planner,
    context: &FamilyContext,
) -> Arc<MemoryDreamService<Planner>> {
    let config = DreamServiceConfig::from_epoch(&context.config_epoch());
    Arc::new(
        MemoryDreamService::new(Arc::clone(pool), planner.clone(), config)
            .with_context(context.clone()),
    )
}

fn project(dry_run: bool) -> DreamRunRequest {
    DreamRunRequest {
        project_id: Some(PROJECT),
        dry_run,
        full_sweep: true,
        ..DreamRunRequest::default()
    }
}

#[tokio::test]
async fn a_project_run_shows_the_planner_evidence_only_vectors_can_find() {
    let fixture = Fixture::new("keep", json!({})).await;
    let run = fixture.service.run(&project(true)).await.expect("run");
    assert_eq!(run.status, "completed", "{:?}", run.error);
    assert_eq!(fixture.related(), [json!([[NEWER, "vector"]])]);
}

#[tokio::test]
async fn an_aggregate_run_shows_the_planner_evidence_only_vectors_can_find() {
    let fixture = Fixture::new("keep", json!({})).await;
    let run = fixture
        .service
        .run_all_due_projects(&DreamRunRequest::default())
        .await
        .expect("run");
    assert_eq!(run.status, "completed", "{:?}", run.error);
    assert_eq!(fixture.related(), [json!([[NEWER, "vector"]])]);
}

#[tokio::test]
async fn an_applied_project_run_reconciles_once_and_stores_the_result() {
    let fixture = Fixture::new("review", json!({})).await;
    let run = fixture.service.run(&project(false)).await.expect("run");
    assert_eq!(run.status, "completed", "{:?}", run.error);
    let summary = run.summary.expect("stored summary");
    assert_eq!(summary["mutations"], 1);
    assert_eq!(fixture.requests.reconciles().len(), 1);
    assert_eq!(summary["reconcile"]["dry_run"], false);
    assert_eq!(summary["reconcile"]["qdrant"]["errors"], 0);
}

#[tokio::test]
async fn an_applied_nightly_run_reconciles_the_changed_scope_once() {
    let fixture = Fixture::with_sql(
        "review",
        json!({}),
        "UPDATE config_state SET revision = 1 WHERE id IS TRUE;",
    )
    .await;
    let outcome = fixture.service.run_nightly().await.expect("nightly run");
    assert!(fixture.older_is_hidden().await, "{outcome}");
    assert_eq!(fixture.requests.reconciles().len(), 1);
}

#[tokio::test]
async fn runs_that_change_nothing_do_not_reconcile() {
    let preview = Fixture::new("review", json!({})).await;
    preview.service.run(&project(true)).await.expect("dry run");
    assert!(!preview.older_is_hidden().await);
    assert!(preview.requests.reconciles().is_empty());

    let unchanged = Fixture::new("keep", json!({})).await;
    let run = unchanged.service.run(&project(false)).await.expect("run");
    assert_eq!(run.summary.expect("stored summary")["mutations"], 0);
    assert!(unchanged.requests.reconciles().is_empty());
}

#[tokio::test]
async fn a_failed_reconcile_keeps_the_applied_run() {
    let fixture = Fixture::new("review", json!({})).await;
    fixture
        .requests
        .fail_reconcile
        .store(true, Ordering::Relaxed);
    let run = fixture.service.run(&project(false)).await.expect("run");
    assert_eq!(run.status, "completed", "{:?}", run.error);
    assert!(fixture.older_is_hidden().await);
    let summary = run.summary.expect("stored summary");
    assert_eq!(summary["reconcile"]["qdrant"]["errors"], 1);
}

#[tokio::test]
async fn a_revert_reconciles_once_after_it_commits() {
    let settings = json!({"memory.dream.reconcile_after_apply": false});
    let fixture = Fixture::new("review", settings).await;
    let run = fixture.service.run(&project(false)).await.expect("run");
    assert!(fixture.older_is_hidden().await);
    assert!(fixture.requests.reconciles().is_empty());

    let result = fixture.service.revert(run.id).await.expect("revert");
    // The kept memory's cursor stamp is restored as well.
    assert_eq!(result["restored"], 2, "{result}");
    assert!(!fixture.older_is_hidden().await);
    assert_eq!(fixture.requests.reconciles(), ["reverted"]);
    assert_eq!(result["reconcile"]["dry_run"], false);

    fixture.service.revert(run.id).await.expect("repeat revert");
    assert_eq!(fixture.requests.reconciles().len(), 1);
}

#[tokio::test]
async fn a_revert_that_restores_nothing_does_not_reconcile() {
    let fixture = Fixture::new("review", json!({})).await;
    let run = fixture.service.run(&project(true)).await.expect("dry run");
    let result = fixture.service.revert(run.id).await.expect("revert");
    assert_eq!(result["success"], true, "{result}");
    assert_eq!(result["restored"], 0);
    assert_eq!(result["deleted_created_memories"], 0);
    assert_eq!(result.get("reconcile"), None);
    assert!(fixture.requests.reconciles().is_empty());
}

#[tokio::test]
async fn a_revert_skips_the_reconcile_when_the_setting_is_off() {
    let settings = json!({
        "memory.dream.reconcile_after_apply": false,
        "memory.dream.reconcile_after_revert": false,
    });
    let fixture = Fixture::new("review", settings).await;
    let run = fixture.service.run(&project(false)).await.expect("run");
    let result = fixture.service.revert(run.id).await.expect("revert");
    assert_eq!(result["restored"], 2, "{result}");
    assert_eq!(result.get("reconcile"), None);
    assert!(fixture.requests.reconciles().is_empty());
}

#[tokio::test]
async fn a_failed_reconcile_keeps_the_committed_revert() {
    let settings = json!({"memory.dream.reconcile_after_apply": false});
    let fixture = Fixture::with_sql("review", settings, BREAK_AFTER_REVERT).await;
    let run = fixture.service.run(&project(false)).await.expect("run");
    let result = fixture.service.revert(run.id).await.expect("revert");
    assert_eq!(result["success"], true, "{result}");
    assert_eq!(result["restored"], 2);
    assert_eq!(result["reconcile_error"], "Memory reconciliation failed");
    let status = fixture.service.status(run.id).await.expect("read the run");
    assert_eq!(status.expect("stored run").status, "reverted");
}

#[tokio::test]
async fn a_bound_run_without_a_vector_store_fails_before_planning() {
    let fixture = Fixture::new("review", json!({"databases.qdrant.url": null})).await;
    let run = fixture.service.run(&project(false)).await.expect("run");
    assert_eq!(run.status, "failed");
    assert_eq!(run.error.as_deref(), Some("dream evidence lookup failed"));
    assert!(fixture.related().is_empty(), "the planner was not asked");
    assert!(!fixture.older_is_hidden().await);
}

#[tokio::test]
async fn a_run_that_loses_its_lease_changes_nothing_and_does_not_reconcile() {
    for loss in [LeaseLoss::Superseded, LeaseLoss::Revoked] {
        let fixture = Fixture::new("review", json!({})).await;
        let strike = (loss, Arc::clone(&fixture.pool), fixture.db.url().to_owned());
        *fixture.planner.loss.lock().expect("lock lease loss") = Some(strike);
        let run = fixture.service.run(&project(false)).await;
        assert!(run.is_err(), "{loss:?}: {run:?}");
        assert_eq!(fixture.related().len(), 1, "{loss:?}: the planner answered");
        assert!(!fixture.older_is_hidden().await, "{loss:?}");
        assert!(fixture.requests.reconciles().is_empty(), "{loss:?}");
    }
}

#[tokio::test]
async fn a_revert_after_its_lease_is_lost_changes_nothing_and_does_not_reconcile() {
    for loss in [LeaseLoss::Superseded, LeaseLoss::Revoked] {
        let settings = json!({"memory.dream.reconcile_after_apply": false});
        let fixture = Fixture::new("review", settings).await;
        let run = fixture.service.run(&project(false)).await.expect("run");
        assert!(fixture.older_is_hidden().await);
        loss.strike(&fixture.pool, fixture.db.url().to_owned())
            .await;
        let reverted = fixture.service.revert(run.id).await;
        assert!(reverted.is_err(), "{loss:?}: {reverted:?}");
        assert!(fixture.older_is_hidden().await, "{loss:?}");
        assert!(fixture.requests.reconciles().is_empty(), "{loss:?}");
        let stored = fixture.service.status(run.id).await.expect("read the run");
        assert_eq!(stored.expect("stored run").status, "completed", "{loss:?}");
    }
}

/// The front door and the scheduler run each call under the binding it was admitted with.
#[tokio::test]
async fn an_admitted_run_never_continues_under_the_next_lease() {
    let fixture = Fixture::new("review", json!({})).await;
    let strike = (
        LeaseLoss::Rebound,
        Arc::clone(&fixture.pool),
        fixture.db.url().to_owned(),
    );
    *fixture.planner.loss.lock().expect("lock lease loss") = Some(strike);
    let admitted = fixture.pool.capture_fence();

    let run = admitted
        .clone()
        .scope(fixture.service.run(&project(false)))
        .await;

    assert!(run.is_err(), "{run:?}");
    assert!(admitted.refused());
    assert_eq!(fixture.related().len(), 1, "the planner answered");
    assert!(!fixture.older_is_hidden().await);
    assert!(fixture.requests.reconciles().is_empty());
}

#[tokio::test]
async fn an_admitted_revert_never_continues_under_the_next_lease() {
    let settings = json!({"memory.dream.reconcile_after_apply": false});
    let fixture = Fixture::new("review", settings).await;
    let run = fixture.service.run(&project(false)).await.expect("run");
    assert!(fixture.older_is_hidden().await);
    let admitted = fixture.pool.capture_fence();
    LeaseLoss::Rebound
        .strike(&fixture.pool, fixture.db.url().to_owned())
        .await;

    let reverted = admitted.clone().scope(fixture.service.revert(run.id)).await;

    assert!(reverted.is_err(), "{reverted:?}");
    assert!(admitted.refused());
    assert!(fixture.older_is_hidden().await);
    assert!(fixture.requests.reconciles().is_empty());

    // The next lease is valid: a call admitted under it does the same work.
    let current = fixture.pool.capture_fence();
    let result = current
        .scope(fixture.service.revert(run.id))
        .await
        .expect("revert under the next lease");
    assert_eq!(result["restored"], 2, "{result}");
    assert!(!fixture.older_is_hidden().await);
}

#[tokio::test]
async fn a_revert_on_a_stopped_service_changes_nothing_and_does_not_reconcile() {
    let settings = json!({"memory.dream.reconcile_after_apply": false});
    let fixture = Fixture::new("review", settings).await;
    let run = fixture.service.run(&project(false)).await.expect("run");
    assert!(fixture.older_is_hidden().await);
    fixture.service.shutdown().await.expect("stop the service");

    let reverted = fixture.service.revert(run.id).await;

    assert!(reverted.is_err(), "{reverted:?}");
    assert!(fixture.older_is_hidden().await);
    assert!(fixture.requests.reconciles().is_empty());
    let stored = fixture.service.status(run.id).await.expect("read the run");
    assert_eq!(stored.expect("stored run").status, "completed");
}

/// A stop ends a revert between two memories. The next revert finishes the rest.
#[tokio::test]
async fn a_revert_stopped_halfway_is_finished_by_the_next_one() {
    let settings = json!({
        "memory.dream.reconcile_after_apply": false,
        "memory.dream.reconcile_after_revert": false,
    });
    let fixture = Fixture::new("review", settings).await;
    fixture.planner.both.store(true, Ordering::Relaxed);
    let run = fixture.service.run(&project(false)).await.expect("run");
    assert_eq!(fixture.hidden().await, 2);

    // A revert goes from the newest snapshot to the oldest, so this holds its last memory.
    let mut blocker = fixture.pool.get().await.expect("open the row blocker");
    let held = blocker.transaction().await.expect("begin the row blocker");
    let blocker_pid: i32 = held
        .query_one(
            "SELECT pg_backend_pid() FROM memories WHERE id = (
                 SELECT memory_id FROM memory_dream_snapshots
                 WHERE run_id = $1 AND applied ORDER BY id LIMIT 1) FOR UPDATE",
            &[&run.id],
        )
        .await
        .expect("hold the last memory")
        .get(0);
    let observer = fixture.pool.get().await.expect("open the wait observer");
    let stop = async {
        tokio::time::timeout(BUDGET / 2, async {
            loop {
                let waiting: bool = observer
                    .query_one(
                        "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                         WHERE datname = current_database() AND $1 = ANY(pg_blocking_pids(pid)))",
                        &[&blocker_pid],
                    )
                    .await
                    .expect("observe the revert's row wait")
                    .get(0);
                if waiting {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the revert waited for the held memory");
        assert_eq!(fixture.hidden().await, 1, "the first memory is restored");
        tokio::time::timeout(BUDGET / 4, fixture.service.shutdown())
            .await
            .expect("the stop does not wait for the held memory")
            .expect("stop the service");
        held.rollback().await.expect("release the held memory");
    };
    let (reverted, ()) = tokio::join!(fixture.service.revert(run.id), stop);

    assert!(reverted.is_err(), "the stop ended the revert: {reverted:?}");
    assert_eq!(fixture.hidden().await, 1, "the second memory stays hidden");
    let stored = fixture.service.status(run.id).await.expect("read the run");
    assert_eq!(stored.expect("stored run").status, "completed");

    let next = dream_service(&fixture.pool, &fixture.planner, &fixture.context);
    let finished = next.revert(run.id).await.expect("finish the revert");
    assert_eq!(finished["success"], true, "{finished}");
    assert_eq!(fixture.hidden().await, 0);
    let stored = next.status(run.id).await.expect("read the run");
    assert_eq!(stored.expect("stored run").status, "reverted");
}

#[tokio::test]
async fn each_run_searches_the_collection_that_is_serving() {
    let fixture = Fixture::new("keep", json!({})).await;
    fixture.service.run(&project(true)).await.expect("run");
    let slot = gobby_memory::serve_handles::serving_slot(&fixture.context).expect("serving slot");
    let mut successor = slot.current().expect("serving generation").binding.clone();
    successor.revision += 1;
    successor.generation = "fixture-successor".into();
    successor.physical_names =
        Some([(ProjectionSourceKind::Memory, "memories_successor".into())].into());
    fixture.serve(successor).await;
    fixture
        .service
        .run(&project(true))
        .await
        .expect("second run");
    // One search per memory in each run.
    assert_eq!(
        fixture.requests.searches(),
        [
            "memories",
            "memories",
            "memories_successor",
            "memories_successor"
        ]
    );
}

#[tokio::test]
async fn each_run_reads_the_live_settings() {
    let mut fixture = Fixture::new("keep", json!({})).await;
    fixture
        .publish("memory.dream.related_evidence_enabled", json!(false))
        .await;
    fixture.service.run(&project(true)).await.expect("run");
    assert!(fixture.requests.searches().is_empty());
    fixture
        .publish("memory.dream.related_evidence_enabled", json!(true))
        .await;
    fixture
        .service
        .run(&project(true))
        .await
        .expect("second run");
    assert_eq!(
        fixture.related(),
        [json!([]), json!([[NEWER, "vector"]])],
        "the second run follows the published change"
    );
    fixture.publish("memory.dream.enabled", json!(false)).await;
    let refused = fixture.service.run(&project(true)).await;
    assert!(
        matches!(refused, Err(DreamServiceError::Disabled)),
        "{refused:?}"
    );
}
