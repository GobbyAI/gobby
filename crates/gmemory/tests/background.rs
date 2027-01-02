//! Memory recovery tests using the native route family's admission and recovery contracts.

use std::{
    collections::VecDeque,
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
    http::{HeaderMap, Request, StatusCode},
    routing::{get, post, put},
};
use gobby_ai::{
    AiState,
    config::{AiConfigSnapshot, SecretSource},
    host::{AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError},
};
use gobby_core::{
    admission::{Admission, Caller},
    config::{EmbeddingConfig, FalkorConfig},
    embedding_generation::{
        CapturedEmbeddingConfig, EmbeddingGenerationSnapshot, EmbeddingGenerationState,
        EmbeddingServingSlot, ProjectionSourceKind, serving_binding,
    },
    falkor::{GraphClient, Row},
    family::{
        ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, FramePublisher,
        LeaseState, PublishRefused, config_channel, lifecycle::SpawnKind,
    },
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    recovery_step::{
        RecoveryProgress, RecoveryRegistry, RecoverySlot, StepInput, StepOutput, StepTiming,
    },
    route_family::{BoxFut, RouteFamily},
    schema::{SchemaRunner, schema_identity},
    write_fence::WriteFence,
};
use gobby_memory::{
    MemoryFamily,
    background::{run_graph_queue_fixture, run_reconcile_fixture},
    graph::maintenance_queue_fixture,
};
use gobby_runtime::{config::ActiveState, secrets::SecretError};
use gobby_test_support::{
    database::{RunDatabase, start_migrated_run_database},
    falkor_store::{ISOLATED_FALKOR_PORT, isolated_falkor},
    hub_guard::{check_test_hub, database_url_for_tests},
};
use serde_json::{Value, json};
use tokio::{
    net::TcpListener,
    sync::{Semaphore, watch},
    task::JoinHandle,
    time::timeout,
};

const SLOT: RecoverySlot = RecoverySlot::MemoryProjectionRepair;
const SCOPES: &str = include_str!("fixtures/mem2/background.json");
const BUDGET: Duration = Duration::from_secs(20);
const DEPLOYMENT: &str = "
    INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
    VALUES ('scope-repair-fixture', 1, 'fixture');";

struct NoPublisher;

impl FramePublisher for NoPublisher {
    fn publish_frames(&self, _: &Value, _: Vec<String>) -> Result<(), PublishRefused> {
        Err(PublishRefused)
    }
}

async fn database() -> RunDatabase {
    tokio::task::spawn_blocking(|| {
        let url = database_url_for_tests().expect("set the isolated test hub URL");
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
            .expect("use an isolated test hub");
        let identity = schema_identity();
        let database = start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut connection = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut connection, "public")?.apply()?;
                Ok(())
            },
        )
        .expect("clone migrated database for scope repair");
        connect_readwrite_without_grant(database.url())
            .expect("connect to the isolated database")
            .batch_execute(DEPLOYMENT)
            .expect("seed the current deployment");
        database
    })
    .await
    .expect("join isolated database setup")
}

async fn context(
    db: &RunDatabase,
    registry: RecoveryRegistry,
    progress: RecoveryProgress,
    lease: watch::Receiver<LeaseState>,
    graph: &GraphFixture,
    vectors: &VectorFixture,
) -> FamilyContext {
    let pool = Arc::new(
        Pool::build(
            db.url(),
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-memory-scope-repair-test".into(),
                acquire_timeout: Duration::from_secs(2),
            },
        )
        .expect("build isolated scope repair pool")
        .with_fence(WriteFence::new("scope-repair-fixture", 1)),
    );
    let mut extensions = Extensions::new();
    extensions.insert(gobby_memory::graph::MaintenanceCoordination::default());
    extensions.insert(registry);
    extensions.insert(progress);
    let snapshot = EmbeddingGenerationSnapshot::read(&pool)
        .await
        .expect("read isolated generation");
    let api_base = format!("{}/v1", vectors.base);
    let settings = json!({
        "databases.falkordb.host": graph.config.host,
        "databases.falkordb.port": graph.config.port,
        "databases.falkordb.password": graph.config.password,
        "databases.falkordb.graph_name": graph.name,
        "databases.qdrant.url": vectors.base,
        "ai.embeddings.api_base": api_base,
        "ai.embeddings.model": "scope-fixture",
        "ai.embeddings.dim": 3,
    });
    let epoch = ConfigEpoch {
        revision: snapshot.revision,
        active_values: Arc::new(settings.as_object().expect("fixture settings").clone()),
    };
    let binding = serving_binding(
        &snapshot,
        CapturedEmbeddingConfig {
            config: EmbeddingConfig {
                api_base,
                model: "scope-fixture".into(),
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
    let serving_lease = Arc::new(
        EmbeddingGenerationState::new(Arc::clone(&pool)).prepare_serving_lease(
            "a157de7b-a63a-4aa4-bbff-4e5c68434868"
                .parse()
                .expect("fixture instance ID"),
            &binding,
            BUDGET * 4,
            0,
        ),
    );
    serving_lease
        .activate()
        .await
        .expect("activate isolated serving lease");
    let slot = Arc::new(EmbeddingServingSlot::default());
    let capture = slot
        .begin_retarget(&binding)
        .expect("prepare isolated serving target");
    slot.publish_retarget(capture, binding, serving_lease)
        .expect("publish isolated serving target");
    extensions.insert_shared(slot);
    let (config_publisher, config) = config_channel(epoch);
    FamilyContext::new(ContextParts {
        publisher: Arc::new(NoPublisher),
        backend: None,
        lease: Some(lease),
        budget: None,
        serve_pool: Some(pool),
        config,
        home: PathBuf::new(),
        degraded: DegradedServices::default(),
        config_publisher,
        startup: None,
        extensions,
    })
}

struct GraphFixture {
    name: String,
    config: FalkorConfig,
    client: GraphClient,
}

impl GraphFixture {
    fn new(db: &RunDatabase) -> Self {
        let isolated = isolated_falkor().expect("validate isolated graph address");
        assert_eq!(isolated.port, ISOLATED_FALKOR_PORT);
        let config = FalkorConfig {
            host: isolated.host,
            port: isolated.port,
            password: Some(isolated.password),
        };
        let name = format!(
            "mem2_scope_repair_{}",
            db.name().expect("isolated database name")
        );
        let client = GraphClient::from_config(&config, &name).expect("connect to isolated graph");
        Self {
            name,
            config,
            client,
        }
    }

    fn query(&mut self, cypher: &str) -> Vec<Row> {
        self.client
            .query(cypher, None)
            .expect("query isolated scope graph")
    }

    fn memory_scopes(&mut self) -> Vec<Value> {
        self.query("MATCH (m:Memory) RETURN m.memory_id AS id, m.project_id AS project, m.is_global AS global, m.marker AS marker ORDER BY id")
            .into_iter()
            .map(|row| json!([row["id"], row["project"], row["global"], row["marker"]]))
            .collect()
    }

    fn entity_scopes(&mut self) -> Vec<Value> {
        self.query("MATCH (e:_Entity) RETURN e.entity_key AS key, e.project_id AS project, e.is_global AS global ORDER BY key")
            .into_iter()
            .map(|row| json!([row["key"], row["project"], row["global"]]))
            .collect()
    }
}

struct VectorFixture {
    base: String,
    entered: Arc<Semaphore>,
    release: Arc<Semaphore>,
    fail_scroll: Arc<AtomicBool>,
    scrolls: Arc<Mutex<Vec<String>>>,
    upserts: Arc<Mutex<Vec<(String, Value)>>>,
    server: JoinHandle<()>,
}

impl VectorFixture {
    async fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind private vector fixture");
        let base = format!(
            "http://{}",
            listener.local_addr().expect("vector fixture address")
        );
        let entered = Arc::new(Semaphore::new(0));
        let release = Arc::new(Semaphore::new(0));
        let fail_scroll = Arc::new(AtomicBool::new(false));
        let scrolls = Arc::new(Mutex::new(Vec::new()));
        let upserts = Arc::new(Mutex::new(Vec::new()));
        let handler_entered = Arc::clone(&entered);
        let handler_release = Arc::clone(&release);
        let recorded = Arc::clone(&upserts);
        let scroll_failure = Arc::clone(&fail_scroll);
        let scroll_requests = Arc::clone(&scrolls);
        let app = Router::new()
            .route("/v1/embeddings", post(move || {
                let entered = Arc::clone(&handler_entered);
                let release = Arc::clone(&handler_release);
                async move {
                    entered.add_permits(1);
                    release.acquire().await.expect("open repair gate").forget();
                    Json(json!({"data": [{"index": 0, "embedding": [1.0, 0.0, 0.0]}]}))
                }
            }))
            .route("/collections/{collection}", get(|| async {
                Json(json!({"result": {"config": {"params": {"vectors": {"size": 3, "distance": "Cosine"}}}}}))
            }))
            .route("/collections/{collection}/points/scroll", post(move |Path(collection): Path<String>| {
                let unavailable = scroll_failure.load(Ordering::Relaxed);
                scroll_requests.lock().expect("scroll request recorder").push(collection);
                async move {
                    if unavailable {
                        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({})));
                    }
                    (StatusCode::OK, Json(json!({"result": {"points": [], "next_page_offset": null}})))
                }
            }))
            .route("/collections/{collection}/points", put(move |Path(collection): Path<String>, Json(body): Json<Value>| {
                let recorded = Arc::clone(&recorded);
                async move {
                    recorded.lock().expect("vector request recorder").push((collection, body));
                    Json(json!({"result": {"status": "completed"}}))
                }
            }));
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("serve private vectors");
        });
        Self {
            base,
            entered,
            release,
            fail_scroll,
            scrolls,
            upserts,
            server,
        }
    }

    fn writes(&self) -> Vec<(String, Value)> {
        self.upserts
            .lock()
            .expect("read vector request recorder")
            .clone()
    }
}

impl Drop for VectorFixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Drop for GraphFixture {
    fn drop(&mut self) {
        if self.client.delete_graph().is_err() {
            eprintln!("could not delete isolated scope repair graph");
        }
    }
}

async fn seed_authoritative_scopes(db: &RunDatabase) {
    let url = db.url().to_owned();
    tokio::task::spawn_blocking(move || {
        connect_readwrite_without_grant(&url)
            .expect("connect to isolated scope fixture")
            .batch_execute(
                "INSERT INTO projects (id, name) VALUES
                    ('00000000-0000-4000-8000-0000000000a1', 'Home'),
                    ('00000000-0000-4000-8000-0000000000b1', 'Foreign');
                 INSERT INTO memories (id, project_id, content, is_global, deleted_at, vector_needs_reindex) VALUES
                    ('00000000-0000-4000-8000-000000000001', '00000000-0000-4000-8000-0000000000a1', 'Hidden memory', false, now(), false),
                    ('00000000-0000-4000-8000-000000000002', '00000000-0000-0000-0000-000000000002', 'Global memory', true, NULL, true),
                    ('00000000-0000-4000-8000-000000000003', '00000000-0000-4000-8000-0000000000b1', 'Foreign memory', false, NULL, false);",
            )
            .expect("seed authoritative example scopes");
    })
    .await
    .expect("join authoritative fixture setup");
}

async fn authoritative_scopes(context: &FamilyContext) -> Vec<Value> {
    context
        .serve_pool()
        .expect("isolated pool")
        .get()
        .await
        .expect("get isolated connection")
        .query("SELECT id::text, project_id::text, is_global, deleted_at IS NOT NULL AS hidden FROM memories ORDER BY id", &[])
        .await
        .expect("read authoritative scopes")
        .into_iter()
        .map(|row| json!([row.get::<_, String>(0), row.get::<_, String>(1), row.get::<_, bool>(2), row.get::<_, bool>(3)]))
        .collect()
}

#[tokio::test]
async fn startup_jobs_finish_before_serving() {
    let db = database().await;
    seed_authoritative_scopes(&db).await;
    let mut graph = GraphFixture::new(&db);
    graph.query(
        "CREATE (:Memory {memory_id: '00000000-0000-4000-8000-000000000001', marker: 'keep'}),
                (:Memory {memory_id: '00000000-0000-4000-8000-000000000002', project_id: '00000000-0000-4000-8000-0000000000a1', is_global: false, marker: 'keep'}),
                (:Memory {memory_id: '00000000-0000-4000-8000-000000000003', project_id: '00000000-0000-4000-8000-0000000000a1', is_global: true, marker: 'keep'}),
                (g:_Entity {entity_key: 'legacy-global'}),
                (f:_Entity {entity_key: 'legacy-foreign', project_id: '00000000-0000-4000-8000-0000000000b1'}),
                (f)-[:REFERENCES]->(g)",
    );
    let before_memory = graph.memory_scopes();
    let before_entities = graph.entity_scopes();
    let expected: Value = serde_json::from_str(SCOPES).expect("scope parity fixture");
    let vectors = VectorFixture::start().await;
    let progress = RecoveryProgress::new();
    let registry = RecoveryRegistry::default();
    let (lease, lease_state) = watch::channel(LeaseState::Active);
    let context = context(
        &db,
        registry.clone(),
        progress.clone(),
        lease_state,
        &graph,
        &vectors,
    )
    .await;
    let fixture = MemoryFamily::record_fixture();
    let family: &dyn RouteFamily<()> = &fixture;
    let (request, _) = Request::builder()
        .uri("/api/memories")
        .extension(Admission::Admitted(Caller::BreakGlass))
        .body(())
        .expect("build admitted memory request")
        .into_parts();

    progress.begin_attempt(1);
    family.start(&context).await.expect("start isolated family");
    progress.succeed(1, RecoverySlot::CoreServices);
    assert_eq!(
        graph.memory_scopes(),
        before_memory,
        "no graph writes before repair"
    );
    assert_eq!(
        graph.entity_scopes(),
        before_entities,
        "no graph writes before repair"
    );
    assert!(
        vectors.writes().is_empty(),
        "no vector writes before repair"
    );
    assert!(
        !family.claims(&request),
        "memory claimed before scope repair"
    );

    let registrations = registry.freeze();
    let repair = registrations
        .iter()
        .find(|registration| registration.slot == SLOT)
        .expect("memory registers its isolated repair step");
    assert_eq!(repair.timing, StepTiming::EveryStart);
    let input = StepInput {
        spawn: SpawnKind::FirstStart,
        restart_horizon_ms: 0,
        drain: None,
        outcome: None,
        barrier: None,
        barrier_complete: None,
    };
    let background_graph = graph.config.clone();
    let graph_name = graph.name.clone();
    let held = async {
        timeout(BUDGET, vectors.entered.acquire())
            .await
            .expect("repair reached embedding gate")
            .expect("embedding gate is open")
            .forget();
        assert!(
            !family.claims(&request),
            "native admission remains held during repair I/O"
        );
        assert!(
            vectors.writes().is_empty(),
            "a held embedding cannot have written a vector"
        );
        tokio::task::spawn_blocking(move || {
            // Replay the Python repair predicate through a separate connection during native I/O.
            GraphClient::from_config(&background_graph, &graph_name)
                .expect("connect concurrent graph writer")
                .query(
                    "MATCH (m:Memory {memory_id: '00000000-0000-4000-8000-000000000003'})
                     WHERE NOT exists(m.project_id) OR NOT exists(m.is_global)
                        OR m.project_id <> '00000000-0000-4000-8000-0000000000b1' OR m.is_global <> false
                     SET m.project_id = '00000000-0000-4000-8000-0000000000b1', m.is_global = false",
                    None,
                )
                .expect("apply the overlapping Python-style scope repair");
        }).await.expect("join concurrent repair writer");
        vectors.release.add_permits(1);
    };
    let (native, ()) = tokio::join!(repair.step.run(&context, input), held);
    assert_eq!(native.expect("repair succeeds"), StepOutput::Done);
    let writes = vectors.writes();
    assert_eq!(
        writes.len(),
        1,
        "only the flagged memory needs a vector write"
    );
    assert_eq!(writes[0].0, "memories");
    let points = writes[0].1["points"].as_array().expect("upsert points");
    assert_eq!(points.len(), 1);
    assert_eq!(points[0]["id"], expected["flagged_vector"][0]);
    assert_eq!(
        points[0]["payload"]["project_id"],
        expected["flagged_vector"][1]
    );
    assert_eq!(
        points[0]["payload"]["is_global"],
        expected["flagged_vector"][2]
    );
    assert_eq!(json!(graph.memory_scopes()), expected["memory_scopes"]);
    assert_eq!(json!(graph.entity_scopes()), expected["entity_scopes"]);
    assert_eq!(
        graph.query("MATCH (:_Entity)-[r:REFERENCES]->(:_Entity) RETURN count(r) AS links")[0]["links"],
        json!(1)
    );
    assert_eq!(
        json!(authoritative_scopes(&context).await),
        expected["authoritative_scopes"]
    );
    let pending: i64 = context
        .serve_pool()
        .expect("isolated pool")
        .get()
        .await
        .expect("open isolated connection")
        .query_one(
            "SELECT count(*) FROM memories WHERE vector_needs_reindex",
            &[],
        )
        .await
        .expect("read pending vector repair count")
        .get(0);
    assert_eq!(
        pending, 0,
        "the successful vector write clears its repair intent"
    );
    assert!(
        !family.claims(&request),
        "a step result alone cannot release admission"
    );
    progress.succeed(1, SLOT);
    assert!(family.claims(&request), "the repaired spawn can serve");

    progress.begin_attempt(2);
    progress.succeed(1, SLOT);
    assert!(
        !family.claims(&request),
        "a prior spawn cannot release a new spawn"
    );
    vectors.release.add_permits(1);
    assert_eq!(
        repair
            .step
            .run(
                &context,
                StepInput {
                    spawn: SpawnKind::Respawn,
                    ..input
                }
            )
            .await
            .expect("retry scope repair on respawn"),
        StepOutput::Done
    );
    assert_eq!(json!(graph.memory_scopes()), expected["memory_scopes"]);
    assert_eq!(json!(graph.entity_scopes()), expected["entity_scopes"]);
    assert_eq!(
        vectors.writes(),
        writes,
        "respawn does not repeat the successful vector write"
    );
    progress.succeed(2, SLOT);
    assert!(family.claims(&request), "the repaired respawn can serve");
    lease.send_replace(LeaseState::Lost);
    assert!(
        !family.claims(&request),
        "lease loss revokes the existing claim"
    );
}

async fn publish(context: &FamilyContext, epoch: ConfigEpoch) {
    context
        .config_publisher()
        .reload(|| async { Ok::<_, ()>(epoch) })
        .await
        .expect("publish fixture settings");
}

#[tokio::test]
async fn graph_outage_keeps_memory_serving_until_a_later_repair() {
    let db = database().await;
    seed_authoritative_scopes(&db).await;
    let mut graph = GraphFixture::new(&db);
    graph.query(
        "CREATE (:Memory {memory_id: '00000000-0000-4000-8000-000000000003', project_id: '00000000-0000-4000-8000-0000000000a1', is_global: true, marker: 'keep'})",
    );
    let stale = graph.memory_scopes();
    let vectors = VectorFixture::start().await;
    vectors.release.add_permits(2);
    let progress = RecoveryProgress::new();
    let registry = RecoveryRegistry::default();
    let (_lease, lease_state) = watch::channel(LeaseState::Active);
    let context = context(
        &db,
        registry.clone(),
        progress.clone(),
        lease_state,
        &graph,
        &vectors,
    )
    .await;
    let fixture = MemoryFamily::record_fixture();
    let family: &dyn RouteFamily<()> = &fixture;
    let (request, _) = Request::builder()
        .uri("/api/memories")
        .extension(Admission::Admitted(Caller::BreakGlass))
        .body(())
        .expect("build admitted memory request")
        .into_parts();
    progress.begin_attempt(1);
    family.start(&context).await.expect("start isolated family");
    progress.succeed(1, RecoverySlot::CoreServices);
    let registrations = registry.freeze();
    let repair = registrations
        .iter()
        .find(|registration| registration.slot == SLOT)
        .expect("memory registers its isolated repair step");
    let input = StepInput {
        spawn: SpawnKind::FirstStart,
        restart_horizon_ms: 0,
        drain: None,
        outcome: None,
        barrier: None,
        barrier_complete: None,
    };

    let reachable = context.config_epoch();
    let closed = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("reserve a closed graph port");
    let port = closed.local_addr().expect("closed graph port").port();
    drop(closed);
    let mut values = (*reachable.active_values).clone();
    values.insert("databases.falkordb.port".into(), json!(port));
    publish(
        &context,
        ConfigEpoch {
            revision: reachable.revision,
            active_values: Arc::new(values),
        },
    )
    .await;
    assert_eq!(
        repair
            .step
            .run(&context, input)
            .await
            .expect("a graph outage does not fail the repair"),
        StepOutput::Done
    );
    progress.succeed(1, SLOT);
    assert!(
        family.claims(&request),
        "memory serves while the graph is unreachable"
    );
    assert_eq!(
        graph.memory_scopes(),
        stale,
        "the outage wrote no graph scope"
    );

    publish(&context, reachable).await;
    assert_eq!(
        repair
            .step
            .run(&context, input)
            .await
            .expect("a later run repairs once the graph returns"),
        StepOutput::Done
    );
    assert_eq!(
        json!(graph.memory_scopes()),
        json!([[
            "00000000-0000-4000-8000-000000000003",
            "00000000-0000-4000-8000-0000000000b1",
            false,
            "keep"
        ]])
    );
}

#[tokio::test]
async fn reconcile_repairs_graph_scope_after_unpublished_start() {
    let db = database().await;
    seed_authoritative_scopes(&db).await;
    let mut graph = GraphFixture::new(&db);
    graph.query(
        "CREATE (:Memory {memory_id: '00000000-0000-4000-8000-000000000003',
            project_id: '00000000-0000-4000-8000-0000000000a1', is_global: true, marker: 'keep'})",
    );
    let stale = graph.memory_scopes();
    let vectors = VectorFixture::start().await;
    let progress = RecoveryProgress::new();
    let registry = RecoveryRegistry::default();
    let (_lease, lease_state) = watch::channel(LeaseState::Active);
    let context = context(
        &db,
        registry.clone(),
        progress.clone(),
        lease_state,
        &graph,
        &vectors,
    )
    .await;
    let mut values = (*context.config_epoch().active_values).clone();
    values.retain(|key, _| key.starts_with("databases.falkordb."));
    publish(&context, ConfigEpoch::unpublished()).await;

    let fixture = MemoryFamily::record_fixture();
    let family: &dyn RouteFamily<()> = &fixture;
    progress.begin_attempt(1);
    family.start(&context).await.expect("start isolated family");
    progress.succeed(1, RecoverySlot::CoreServices);
    let registrations = registry.freeze();
    let repair = registrations
        .iter()
        .find(|registration| registration.slot == SLOT)
        .expect("memory registers its isolated repair step");
    let input = StepInput {
        spawn: SpawnKind::FirstStart,
        restart_horizon_ms: 0,
        drain: None,
        outcome: None,
        barrier: None,
        barrier_complete: None,
    };
    assert_eq!(
        repair
            .step
            .run(&context, input)
            .await
            .expect("start repair"),
        StepOutput::Done,
    );
    progress.succeed(1, SLOT);
    assert_eq!(
        graph.memory_scopes(),
        stale,
        "unpublished graph is untouched"
    );

    publish(
        &context,
        ConfigEpoch {
            revision: 1,
            active_values: Arc::new(values),
        },
    )
    .await;
    let delay = timeout(BUDGET, run_reconcile_fixture(&context, None))
        .await
        .expect("reconcile completes");
    assert!(
        delay.is_some(),
        "the same recovery attempt admits reconcile"
    );
    assert_eq!(
        graph.memory_scopes(),
        vec![json!([
            "00000000-0000-4000-8000-000000000003",
            "00000000-0000-4000-8000-0000000000b1",
            false,
            "keep"
        ])],
        "reconcile repairs the scope skipped during startup",
    );
}

async fn reconcile_fixture_ddl(db: &RunDatabase, sql: &'static str) {
    let url = db.url().to_owned();
    tokio::task::spawn_blocking(move || {
        connect_readwrite_without_grant(&url)
            .expect("connect as the isolated schema owner")
            .batch_execute(sql)
            .expect("change the isolated memory table")
    })
    .await
    .expect("join isolated memory table change");
}

#[tokio::test]
async fn reconcile_job_matches_python() {
    let db = database().await;
    let mut graph = GraphFixture::new(&db);
    graph.query(
        "CREATE (e:_Entity {entity_key: 'stale', name: 'Stale entity', embedding_dim: 2}),
                (m:Memory {memory_id: '00000000-0000-4000-8000-000000000003'}),
                (e)-[:MENTIONED_IN]->(m)",
    );
    let vectors = VectorFixture::start().await;
    let progress = RecoveryProgress::new();
    let (lease, lease_state) = watch::channel(LeaseState::Active);
    let context = context(
        &db,
        RecoveryRegistry::default(),
        progress.clone(),
        lease_state,
        &graph,
        &vectors,
    )
    .await;
    let connection = context
        .serve_pool()
        .expect("isolated pool")
        .get()
        .await
        .expect("open isolated connection");
    connection
        .batch_execute(
            "INSERT INTO projects (id, name) VALUES
                ('00000000-0000-4000-8000-0000000000a1', 'Home');
             INSERT INTO memories (id, project_id, content, is_global, vector_needs_reindex) VALUES
                ('00000000-0000-4000-8000-000000000003', '00000000-0000-4000-8000-0000000000a1',
                 'Memory with a current marker and a missing vector', false, false);",
        )
        .await
        .expect("seed memory without a pending reindex");
    drop(connection);

    progress.begin_attempt(1);
    progress.succeed(1, RecoverySlot::CoreServices);
    assert_eq!(run_reconcile_fixture(&context, None).await, None);
    assert!(vectors.writes().is_empty());
    let entity_dimension = "MATCH (e:_Entity {entity_key: 'stale'}) RETURN e.embedding_dim AS dim";
    assert_eq!(graph.query(entity_dimension)[0]["dim"], json!(2));

    progress.succeed(1, SLOT);
    vectors.release.add_permits(2);
    let delay = timeout(BUDGET, run_reconcile_fixture(&context, None))
        .await
        .expect("reconcile pass completes");
    let writes = vectors.writes();
    assert_eq!(
        writes.len(),
        1,
        "repaired spawn refills an empty vector collection"
    );
    assert_eq!(writes[0].0, "memories");
    assert_eq!(
        writes[0].1["points"][0]["id"],
        "00000000-0000-4000-8000-000000000003"
    );
    assert_eq!(delay, Some(Duration::from_secs(24 * 60 * 60)));
    assert_eq!(graph.query(entity_dimension)[0]["dim"], json!(3));

    let slot = gobby_memory::serve_handles::serving_slot(&context).expect("isolated serving slot");
    let current = slot.current().expect("initial serving generation");
    let mut successor = current.binding.clone();
    successor.revision += 1;
    successor.generation = "fixture-successor".into();
    successor.physical_names =
        Some([(ProjectionSourceKind::Memory, "memories_successor".into())].into());
    let successor_lease = Arc::new(
        EmbeddingGenerationState::new(context.serve_pool().expect("isolated pool"))
            .prepare_serving_lease(
                "a157de7b-a63a-4aa4-bbff-4e5c68434868"
                    .parse()
                    .expect("fixture instance ID"),
                &successor,
                BUDGET * 4,
                0,
            ),
    );
    let capture = slot
        .begin_retarget(&successor)
        .expect("begin successor retarget");
    successor_lease
        .activate()
        .await
        .expect("activate successor lease");
    slot.publish_retarget(capture, successor, successor_lease)
        .expect("publish successor generation");
    assert!(current.lease.assert_serving().is_err());
    vectors.release.add_permits(1);
    assert_eq!(
        timeout(BUDGET, run_reconcile_fixture(&context, None))
            .await
            .expect("successor pass completes"),
        delay
    );
    let successor_writes = vectors.writes();
    let destinations: Vec<_> = successor_writes
        .iter()
        .map(|(collection, _)| collection.as_str())
        .collect();
    assert_eq!(
        destinations,
        ["memories", "memories_successor"],
        "after retarget, refill writes only to the serving collection"
    );
    assert_eq!(successor_writes[0], writes[0]);
    assert_eq!(
        *vectors.scrolls.lock().expect("scroll request recorder"),
        ["memories", "memories_successor"],
        "each pass reads the current serving collection"
    );
    for (_, body) in &successor_writes[1..] {
        assert_eq!(body["points"][0]["id"], writes[0].1["points"][0]["id"]);
    }

    vectors.fail_scroll.store(true, Ordering::Relaxed);
    assert_eq!(
        run_reconcile_fixture(&context, None).await,
        Some(Duration::from_secs(5 * 60))
    );
    let shorter_interval = Duration::from_secs(60);
    assert_eq!(
        run_reconcile_fixture(&context, Some(shorter_interval)).await,
        Some(shorter_interval)
    );
    assert_eq!(vectors.writes(), successor_writes);

    reconcile_fixture_ddl(&db, "ALTER TABLE memories RENAME TO unavailable_memories").await;
    vectors.fail_scroll.store(false, Ordering::Relaxed);
    let storage_retry = timeout(BUDGET, run_reconcile_fixture(&context, None)).await;
    reconcile_fixture_ddl(&db, "ALTER TABLE unavailable_memories RENAME TO memories").await;
    assert_eq!(
        storage_retry.expect("storage failure returns"),
        Some(Duration::from_secs(5 * 60))
    );

    progress.begin_attempt(2);
    progress.succeed(1, SLOT);
    assert_eq!(run_reconcile_fixture(&context, None).await, None);
    progress.succeed(2, SLOT);
    lease.send_replace(LeaseState::Lost);
    assert_eq!(run_reconcile_fixture(&context, None).await, None);
    assert_eq!(vectors.writes(), successor_writes);
}

enum QueueReply {
    CompleteWithStaleSuccessor,
    Malformed,
    Retryable,
    Empty,
}

struct QueueHost {
    pool: Arc<Pool>,
    replies: Mutex<VecDeque<QueueReply>>,
}

impl AiHost for QueueHost {
    fn send(&self, _: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        Box::pin(async move {
            let reply = self
                .replies
                .lock()
                .expect("queue generation replies")
                .pop_front()
                .expect("unexpected graph generation request");
            let content = match reply {
                QueueReply::CompleteWithStaleSuccessor => {
                    self.pool
                        .get()
                        .await
                        .expect("queue database connection")
                        .execute(
                            "UPDATE memories SET graph_processed = true, graph_status = 'completed'
                             WHERE id = 'a6000000-0000-4000-8000-000000000006'",
                            &[],
                        )
                        .await
                        .expect("complete the next selected row before its turn");
                    r#"{"entities":[]}"#
                }
                QueueReply::Malformed => "{invalid fixture response",
                QueueReply::Retryable => {
                    return Err(TransportError::Connect(
                        "synthetic graph model outage".into(),
                    ));
                }
                QueueReply::Empty => r#"{"entities":[]}"#,
            };
            Ok(HostResponse {
                status: StatusCode::OK,
                headers: HeaderMap::new(),
                body: json!({"choices": [{"message": {"content": content}}]})
                    .to_string()
                    .into(),
            })
        })
    }

    fn run(&self, _: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        panic!("graph queue must use the synthetic generation endpoint")
    }

    fn which(&self, _: &str) -> Option<PathBuf> {
        None
    }

    fn jitter(&self, low: f64, _: f64) -> f64 {
        low
    }
}

struct QueueSecrets;

impl SecretSource for QueueSecrets {
    fn open_sealed<'a>(
        &'a self,
        _: &'a str,
        _: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        panic!("synthetic queue endpoint is keyless")
    }

    fn secret<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        Box::pin(async { Ok(None) })
    }
}

fn queue_context(
    pool: Arc<Pool>,
    progress: RecoveryProgress,
    lease: watch::Receiver<LeaseState>,
    host: Arc<QueueHost>,
) -> FamilyContext {
    let values = json!({
        "databases.falkordb.host": "127.0.0.1",
        "databases.falkordb.port": 9,
        "databases.falkordb.password": "synthetic-unused-queue-password",
        "databases.falkordb.graph_name": "unused_queue_graph",
        "knowledge_graph_queue.batch_size": 3,
        "knowledge_graph_queue.max_deterministic_attempts": 2,
        "memory.kg.candidates": ["endpoint:queue-fixture/queue-model"],
        "ai.generation.endpoints.queue-fixture.api_base": "http://127.0.0.1:9/v1",
        "ai.generation.endpoints.queue-fixture.model": "queue-model",
        "ai.generation.endpoints.queue-fixture.protocol": "openai-compatible"
    });
    let document = serde_json::from_value(json!({
        "active_values": values,
        "active_bindings": {},
        "desired_values": {},
        "desired_bindings": {},
        "desired_overrides": {},
        "pending_restart_keys": [],
        "failed_live_keys": {}
    }))
    .expect("queue active settings");
    let ai = AiConfigSnapshot::from_active(
        ActiveState {
            revision: 0,
            document,
        },
        "memory-queue-test",
    )
    .expect("queue endpoint snapshot");
    let (_, ai_config) = watch::channel(Some(Arc::new(ai)));
    let mut extensions = Extensions::new();
    extensions.insert(gobby_memory::graph::MaintenanceCoordination::default());
    let state = AiState::new(ai_config, Arc::new(QueueSecrets), host);
    extensions.insert(gobby_memory::serve_handles::GraphGeneration(Arc::new(
        gobby_ai::llm::TextGenerationService::new(Arc::clone(&state)),
    )));
    extensions.insert(state);
    extensions.insert(progress);
    let (config_publisher, config) = config_channel(ConfigEpoch {
        revision: 0,
        active_values: Arc::new(values.as_object().expect("queue settings").clone()),
    });
    FamilyContext::new(ContextParts {
        publisher: Arc::new(NoPublisher),
        backend: None,
        lease: Some(lease),
        budget: None,
        serve_pool: Some(pool),
        config,
        home: PathBuf::new(),
        degraded: DegradedServices::default(),
        config_publisher,
        startup: None,
        extensions,
    })
}

async fn queue_states(pool: &Pool) -> Vec<(String, bool, i32)> {
    pool.get()
        .await
        .expect("queue database connection")
        .query(
            "SELECT graph_status, graph_processed, graph_attempts FROM memories ORDER BY created_at",
            &[],
        )
        .await
        .expect("read queue status")
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect()
}

struct QueueWarnings(Mutex<Vec<String>>);

static WARNINGS: QueueWarnings = QueueWarnings(Mutex::new(Vec::new()));

impl log::Log for QueueWarnings {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        let line = record.args().to_string();
        if line.starts_with("Graph queue") {
            self.0.lock().expect("queue warnings").push(line);
        }
    }

    fn flush(&self) {}
}

/// Needs its own process for the logger, as nextest gives every test.
#[tokio::test]
async fn graph_queue_matches_python() {
    log::set_logger(&WARNINGS).expect("install the capturing logger");
    log::set_max_level(log::LevelFilter::Warn);
    let database = database().await;
    let pool = Arc::new(
        Pool::build(
            database.url(),
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-memory-graph-queue-test".into(),
                acquire_timeout: Duration::from_secs(2),
            },
        )
        .expect("build isolated graph queue pool")
        .with_fence(WriteFence::new("scope-repair-fixture", 1)),
    );
    pool.get()
        .await
        .expect("queue database connection")
        .batch_execute(
            "INSERT INTO projects (id, name) VALUES
                ('a6000000-0000-4000-8000-000000000001', 'Queue fixture');
             INSERT INTO memories
                (id, project_id, content, rationale, created_at, deleted_at, graph_processed, graph_status)
             VALUES
                ('a6000000-0000-4000-8000-000000000005', 'a6000000-0000-4000-8000-000000000001',
                 'Deleted', 'Queue fixture', '2020-01-01', '2020-02-01', false, 'pending'),
                ('a6000000-0000-4000-8000-000000000004', 'a6000000-0000-4000-8000-000000000001',
                 'Oldest live', 'Queue fixture', '2020-01-02', NULL, false, 'pending'),
                ('a6000000-0000-4000-8000-000000000006', 'a6000000-0000-4000-8000-000000000001',
                 'Stale selection', 'Queue fixture', '2020-01-03', NULL, false, 'pending'),
                ('a6000000-0000-4000-8000-000000000003', 'a6000000-0000-4000-8000-000000000001',
                 'Deterministic', 'Queue fixture', '2020-01-04', NULL, false, 'pending'),
                ('a6000000-0000-4000-8000-000000000002', 'a6000000-0000-4000-8000-000000000001',
                 'Retryable', 'Queue fixture', '2020-01-05', NULL, false, 'pending');
             INSERT INTO prompts (id, name, content, variables, scope) VALUES
                (gen_random_uuid(), 'memory/extract_entities', '{{ content }}', '{}', 'global'),
                (gen_random_uuid(), 'memory/extract_relations', '{{ content }}', '{}', 'global'),
                (gen_random_uuid(), 'memory/delete_relations', 'No stale relations.', '{}', 'global');",
        )
        .await
        .expect("seed scoped queue rows and prompts");
    let host = Arc::new(QueueHost {
        pool: Arc::clone(&pool),
        replies: Mutex::new(VecDeque::from([
            QueueReply::CompleteWithStaleSuccessor,
            QueueReply::Malformed,
            QueueReply::Malformed,
            QueueReply::Retryable,
            QueueReply::Empty,
        ])),
    });
    let progress = RecoveryProgress::new();
    let (lease, lease_state) = watch::channel(LeaseState::Active);
    let context = queue_context(
        Arc::clone(&pool),
        progress.clone(),
        lease_state,
        Arc::clone(&host),
    );
    let (_, queue) = maintenance_queue_fixture(&context).expect("construct graph queue");
    let pending = ("pending".to_owned(), false, 0);
    let completed = ("completed".to_owned(), true, 0);
    let pass = || run_graph_queue_fixture(&context, &queue);

    progress.begin_attempt(1);
    progress.succeed(1, RecoverySlot::CoreServices);
    assert_eq!(pass().await.expect("pass before repair"), 0);
    assert_eq!(queue_states(&pool).await, vec![pending.clone(); 5]);

    progress.succeed(1, SLOT);
    assert_eq!(
        pass().await.expect("oldest live batch"),
        1,
        "the repaired spawn completes its oldest live queued memory"
    );
    assert_eq!(
        queue_states(&pool).await,
        [
            pending.clone(),
            completed.clone(),
            completed.clone(),
            ("pending".into(), false, 1),
            pending.clone()
        ]
    );
    assert_eq!(pass().await.expect("strike and transient batch"), 0);
    let failed = ("failed".to_owned(), true, 2);
    assert_eq!(
        queue_states(&pool).await,
        [
            pending.clone(),
            completed.clone(),
            completed.clone(),
            failed.clone(),
            pending.clone()
        ]
    );

    progress.begin_attempt(2);
    assert_eq!(pass().await.expect("prior spawn cannot admit the queue"), 0);
    progress.succeed(2, RecoverySlot::CoreServices);
    progress.succeed(2, SLOT);
    assert_eq!(pass().await.expect("retry the pending memory"), 1);
    assert_eq!(
        queue_states(&pool).await,
        [
            pending,
            completed.clone(),
            completed.clone(),
            failed,
            completed
        ]
    );

    pool.get()
        .await
        .expect("queue database connection")
        .execute(
            "UPDATE memories SET graph_processed = false, graph_status = 'pending'
             WHERE id = 'a6000000-0000-4000-8000-000000000002'",
            &[],
        )
        .await
        .expect("enqueue one memory before lease loss");
    lease.send_replace(LeaseState::Lost);
    assert_eq!(
        pass().await.expect("inactive lease cannot run the queue"),
        0
    );
    assert!(
        host.replies
            .lock()
            .expect("queue generation replies")
            .is_empty()
    );
    let failed = |id: u8, status: &str| {
        format!(
            "Graph queue entry failed memory_id=a6000000-0000-4000-8000-00000000000{id} \
             status=\"{status}\" error_class=\"Graph extraction failed\""
        )
    };
    assert_eq!(
        *WARNINGS.0.lock().expect("queue warnings"),
        [
            failed(3, "deterministic_failure"),
            failed(3, "deterministic_failure"),
            failed(2, "retryable_failure"),
        ],
        "each failed entry is named once per pass"
    );
}
