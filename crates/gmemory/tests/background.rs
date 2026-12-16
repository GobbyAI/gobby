//! Memory recovery tests using the native route family's admission and recovery contracts.

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json, Router,
    extract::Path,
    http::Request,
    routing::{get, post, put},
};
use gobby_core::{
    admission::{Admission, Caller},
    config::{EmbeddingConfig, FalkorConfig},
    embedding_generation::{
        CapturedEmbeddingConfig, EmbeddingGenerationSnapshot, EmbeddingGenerationState,
        EmbeddingServingSlot, serving_binding,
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
    route_family::RouteFamily,
    schema::{SchemaRunner, schema_identity},
};
use gobby_memory::MemoryFamily;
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
        start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut connection = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut connection, "public")?.apply()?;
                Ok(())
            },
        )
        .expect("clone migrated database for scope repair")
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
        .expect("build isolated scope repair pool"),
    );
    let mut extensions = Extensions::new();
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
    extensions.insert(slot);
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
        let isolated = isolated_falkor()
            .expect("validate isolated graph address")
            .expect("configure isolated graph credential");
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
        let upserts = Arc::new(Mutex::new(Vec::new()));
        let handler_entered = Arc::clone(&entered);
        let handler_release = Arc::clone(&release);
        let recorded = Arc::clone(&upserts);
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
async fn graph_outage_holds_admission_until_the_same_spawn_repairs() {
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
    assert!(
        repair.step.run(&context, input).await.is_err(),
        "a configured graph outage fails the repair"
    );
    progress.fail(1, SLOT);
    assert!(
        !family.claims(&request),
        "a graph outage keeps admission closed"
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
            .expect("the same spawn repairs once the graph returns"),
        StepOutput::Done
    );
    progress.succeed(1, SLOT);
    assert!(
        family.claims(&request),
        "the same spawn serves after its repair succeeds"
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
