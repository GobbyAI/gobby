//! The reconcile pass deletes only under the current write fence, and only confirmed orphans.
//!
//! A private vector store and a relay in front of the isolated graph change the world at one
//! exact moment of the pass, so each row places its change between two known steps.

use std::{
    collections::BTreeSet,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    routing::{get, post, put},
};
use gobby_core::{
    config::{EmbeddingConfig, FalkorConfig},
    embedding_generation::{
        CapturedEmbeddingConfig, EmbeddingGenerationSnapshot, EmbeddingGenerationState,
        EmbeddingServingSlot, serving_binding,
    },
    falkor::GraphClient,
    family::{
        ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, FramePublisher,
        LeaseState, PublishRefused, config_channel, lifecycle::SpawnKind,
    },
    postgres::connect_readwrite_without_grant,
    postgres_pool::{FenceCapture, Pool, PoolSettings},
    recovery_step::{RecoveryProgress, RecoveryRegistry, RecoverySlot, Registration, StepInput},
    route_family::RouteFamily,
    schema::{SchemaRunner, schema_identity},
    write_fence::WriteFence,
};
use gobby_memory::{MemoryFamily, background::run_reconcile_fixture};
use gobby_test_support::{
    database::{RunDatabase, start_migrated_run_database},
    falkor_store::{ISOLATED_FALKOR_PORT, isolated_falkor},
    hub_guard::{check_test_hub, database_url_for_tests},
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::watch,
    task::JoinHandle,
    time::timeout,
};
use uuid::Uuid;

const BUDGET: Duration = Duration::from_secs(30);
const DAY: Option<Duration> = Some(Duration::from_secs(24 * 60 * 60));
/// The delay after a pass that ended with an error.
const RETRY: Option<Duration> = Some(Duration::from_secs(5 * 60));
/// The delete batch size of both stores.
const BATCH: usize = 500;
const DEPLOYMENT: &str = "reconcile-fence-fixture";
/// Live, with a vector and a graph node.
const KEPT: &str = "5e1f0000-0000-4000-8000-0000000000a1";
/// Live, with neither: a pass with authority embeds it.
const MISSING: &str = "5e1f0000-0000-4000-8000-0000000000a2";
/// Created while the pass runs.
const CREATED: &str = "5e1f0000-0000-4000-8000-0000000000a3";
const SEED: &str = "
INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret) VALUES
  ('reconcile-fence-fixture', 1, 'fixture');
INSERT INTO projects (id, name) VALUES
  ('5e1f0000-0000-4000-8000-000000000001', 'reconcile fence');
INSERT INTO memories (id, project_id, content, vector_needs_reindex) VALUES
  ('5e1f0000-0000-4000-8000-0000000000a1', '5e1f0000-0000-4000-8000-000000000001', 'Kept', false),
  ('5e1f0000-0000-4000-8000-0000000000a2', '5e1f0000-0000-4000-8000-000000000001', 'Missing', false);";
const CREATE_MEMORY: &str = "
INSERT INTO memories (id, project_id, content, vector_needs_reindex) VALUES
  ('5e1f0000-0000-4000-8000-0000000000a3', '5e1f0000-0000-4000-8000-000000000001', 'Created', false);";
/// The first orphan's memory comes back and asks for no projection of its own.
const RESTORE_ORPHAN: &str = "
INSERT INTO memories (id, project_id, content, vector_needs_reindex) VALUES
  ('0bad0000-0000-4000-8000-000000000000', '5e1f0000-0000-4000-8000-000000000001', 'Restored', false);";
const HIDE_ORPHAN: &str = "
INSERT INTO memories (id, project_id, content, vector_needs_reindex, deleted_at) VALUES
  ('0bad0000-0000-4000-8000-000000000000', '5e1f0000-0000-4000-8000-000000000001', 'Hidden', false, now());";

struct NoPublisher;

impl FramePublisher for NoPublisher {
    fn publish_frames(&self, _: &Value, _: Vec<String>) -> Result<(), PublishRefused> {
        Ok(())
    }
}

/// A point in the pass where a change happens once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Moment {
    GraphRepairConnect,
    /// The memory ids are read; the vector ids are not.
    VectorListing,
    /// The first vector batch is confirmed; its points still exist.
    VectorDelete,
    /// The first vector batch is deleted.
    VectorBatch,
    /// The memory ids are read; the graph node ids are not.
    GraphListing,
    /// The first graph delete is confirmed; its nodes still exist.
    GraphDelete,
    /// The first graph batch is deleted.
    GraphBatch,
    /// The first scope repair page has reached the graph, before the next page starts.
    GraphRepairPage,
    GraphRepairLastPage,
    GraphRepairUnscoped,
    GraphRepairUnflagged,
}

#[derive(Clone, Copy, Debug)]
enum Change {
    Supersede,
    Revoke,
    /// The daemon loses its lease and takes the next one, so the pool is current again.
    Regain,
    CreateWithVector,
    CreateWithNode,
    RestoreOrphan,
}

const LOSSES: [Change; 3] = [Change::Supersede, Change::Revoke, Change::Regain];

struct Script {
    step: Option<(Moment, Change)>,
    fired: AtomicBool,
    database: String,
    pool: Arc<Pool>,
    points: Arc<Mutex<BTreeSet<String>>>,
    graph: FalkorConfig,
    graph_name: String,
}

impl Script {
    async fn reach(&self, moment: Moment) {
        let Some((expected, change)) = self.step else {
            return;
        };
        if expected == moment && !self.fired.swap(true, Ordering::SeqCst) {
            self.apply(change).await;
        }
    }

    async fn apply(&self, change: Change) {
        match change {
            Change::Supersede => {
                self.execute("UPDATE deployment_runtime SET fencing_epoch = 2")
                    .await;
            }
            Change::Revoke => self.pool.revoke_fence(),
            Change::Regain => {
                self.execute("UPDATE deployment_runtime SET fencing_epoch = 2")
                    .await;
                self.pool.rebind_fence(WriteFence::new(DEPLOYMENT, 2));
            }
            Change::RestoreOrphan => self.execute(RESTORE_ORPHAN).await,
            Change::CreateWithVector => {
                self.execute(CREATE_MEMORY).await;
                self.points
                    .lock()
                    .expect("vector points")
                    .insert(CREATED.to_owned());
            }
            Change::CreateWithNode => {
                self.execute(CREATE_MEMORY).await;
                let (config, name) = (self.graph.clone(), self.graph_name.clone());
                tokio::task::spawn_blocking(move || {
                    GraphClient::from_config(&config, &name)
                        .expect("connect to the isolated graph")
                        .query(
                            &format!(
                                "CREATE (:_Entity {{entity_key: 'created', name: 'Created', embedding_dim: 3}})
                                 -[:MENTIONED_IN]->(:Memory {{memory_id: '{CREATED}'}})"
                            ),
                            None,
                        )
                        .expect("create the node of the new memory");
                })
                .await
                .expect("join the node creation");
            }
        }
    }

    async fn execute(&self, sql: &'static str) {
        execute(&self.database, sql).await;
    }
}

async fn execute(database: &str, sql: &'static str) {
    let url = database.to_owned();
    tokio::task::spawn_blocking(move || {
        connect_readwrite_without_grant(&url)
            .expect("connect to the private database")
            .batch_execute(sql)
            .expect("change the private database");
    })
    .await
    .expect("join the database change");
}

async fn database() -> RunDatabase {
    tokio::task::spawn_blocking(|| {
        let url = database_url_for_tests().expect("set the isolated test hub URL");
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
            .expect("connect to the isolated test hub");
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
        .expect("clone a migrated database for the reconcile")
    })
    .await
    .expect("join the database fixture")
}

/// The private vector store: it lists every point at once and records each write.
#[derive(Clone)]
struct VectorStore {
    script: Arc<Script>,
    listings: Arc<Mutex<usize>>,
    upserts: Arc<Mutex<Vec<String>>>,
    outage: Arc<AtomicBool>,
}

async fn list_points(State(store): State<VectorStore>) -> (StatusCode, Json<Value>) {
    if store.outage.load(Ordering::SeqCst) {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({})));
    }
    *store.listings.lock().expect("listing count") += 1;
    store.script.reach(Moment::VectorListing).await;
    let points: Vec<_> = store
        .script
        .points
        .lock()
        .expect("vector points")
        .iter()
        .map(|id| json!({"id": id}))
        .collect();
    (
        StatusCode::OK,
        Json(json!({"result": {"points": points, "next_page_offset": null}, "status": "ok"})),
    )
}

async fn delete_points(
    State(store): State<VectorStore>,
    Json(payload): Json<Value>,
) -> Json<Value> {
    store.script.reach(Moment::VectorDelete).await;
    {
        let mut points = store.script.points.lock().expect("vector points");
        for id in payload["points"].as_array().expect("delete by point ID") {
            points.remove(id.as_str().expect("point ID"));
        }
    }
    store.script.reach(Moment::VectorBatch).await;
    Json(json!({"result": {"status": "completed"}}))
}

async fn upsert_points(
    State(store): State<VectorStore>,
    Json(payload): Json<Value>,
) -> Json<Value> {
    for point in payload["points"].as_array().expect("upsert points") {
        let id = point["id"].as_str().expect("point ID").to_owned();
        store.upserts.lock().expect("upserts").push(id.clone());
        store
            .script
            .points
            .lock()
            .expect("vector points")
            .insert(id);
    }
    Json(json!({"result": {"status": "completed"}}))
}

async fn serve_vectors(store: VectorStore) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind the private vector store");
    let base = format!(
        "http://{}",
        listener.local_addr().expect("vector store address")
    );
    let app = Router::new()
        .route(
            "/v1/embeddings",
            post(|| async { Json(json!({"data": [{"index": 0, "embedding": [1.0, 0.0, 0.0]}]})) }),
        )
        .route(
            "/collections/{collection}",
            get(|| async {
                Json(json!({"result": {"config": {"params": {
                    "vectors": {"size": 3, "distance": "Cosine"},
                }}}}))
            }),
        )
        .route("/collections/{collection}/points/scroll", post(list_points))
        .route(
            "/collections/{collection}/points",
            put(upsert_points).post(|| async { Json(json!({"result": [], "status": "ok"})) }),
        )
        .route(
            "/collections/{collection}/points/delete",
            post(delete_points),
        )
        .route(
            "/collections/{collection}/points/search",
            post(|| async { Json(json!({"result": [], "status": "ok"})) }),
        )
        .with_state(store);
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve the private vector store");
    });
    (base, server)
}

fn names(request: &[u8], text: &[u8]) -> bool {
    request.windows(text.len()).any(|part| part == text)
}

/// Pass one graph connection through and report the listing and the first delete.
async fn relay(mut client: TcpStream, script: Arc<Script>) {
    script.reach(Moment::GraphRepairConnect).await;
    let mut store = TcpStream::connect((script.graph.host.as_str(), script.graph.port))
        .await
        .expect("connect to the isolated graph");
    let mut request = Vec::new();
    let mut sent = vec![0; 16 * 1024];
    let mut received = vec![0; 16 * 1024];
    loop {
        tokio::select! {
            read = client.read(&mut sent) => {
                let Ok(count @ 1..) = read else { return };
                request.extend_from_slice(&sent[..count]);
                if names(&request, b"RETURN DISTINCT m.memory_id") {
                    script.reach(Moment::GraphListing).await;
                }
                if names(&request, b"DETACH DELETE") {
                    script.reach(Moment::GraphDelete).await;
                }
                if store.write_all(&sent[..count]).await.is_err() {
                    return;
                }
            }
            read = store.read(&mut received) => {
                let Ok(count @ 1..) = read else { return };
                if names(&request, b"DETACH DELETE") {
                    script.reach(Moment::GraphBatch).await;
                }
                if names(&request, b"SET m.project_id = project_id") {
                    script.reach(Moment::GraphRepairPage).await;
                    if names(&request, b"6e1f0000-0000-4000-8000-000000000500") {
                        script.reach(Moment::GraphRepairLastPage).await;
                    }
                }
                if names(&request, b"SET e.project_id = $global_project_id") {
                    script.reach(Moment::GraphRepairUnscoped).await;
                }
                if names(&request, b"SET e.is_global = CASE") {
                    script.reach(Moment::GraphRepairUnflagged).await;
                }
                request.clear();
                if client.write_all(&received[..count]).await.is_err() {
                    return;
                }
            }
        }
    }
}

async fn serve_graph(script: Arc<Script>) -> (u16, JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind the graph relay");
    let port = listener.local_addr().expect("graph relay address").port();
    let server = tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            tokio::spawn(relay(client, Arc::clone(&script)));
        }
    });
    (port, server)
}

fn orphan(index: usize) -> String {
    Uuid::from_u128(0x0bad_0000_0000_4000_8000_0000_0000_0000 + index as u128).to_string()
}

/// One pass over private stores that hold the live memories and `orphans` in each store.
struct Stage {
    context: FamilyContext,
    script: Arc<Script>,
    vectors: VectorStore,
    graph: GraphClient,
    vector_server: JoinHandle<()>,
    graph_server: JoinHandle<()>,
    _lease: watch::Sender<LeaseState>,
    _database: RunDatabase,
}

impl Drop for Stage {
    fn drop(&mut self) {
        self.vector_server.abort();
        self.graph_server.abort();
        if self.graph.delete_graph().is_err() {
            eprintln!("could not delete the isolated reconcile graph");
        }
    }
}

impl Stage {
    async fn new(orphans: usize, step: Option<(Moment, Change)>) -> Self {
        Self::with_fence(orphans, step, Some(WriteFence::new(DEPLOYMENT, 1))).await
    }

    async fn with_fence(
        orphans: usize,
        step: Option<(Moment, Change)>,
        fence: Option<WriteFence>,
    ) -> Self {
        let database = database().await;
        execute(database.url(), SEED).await;
        let pool = Pool::build(
            database.url(),
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-memory-reconcile-fence-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("build the private pool");
        let pool = Arc::new(match fence {
            Some(fence) => pool.with_fence(fence),
            None => pool,
        });

        let isolated = isolated_falkor()
            .expect("validate the isolated graph address")
            .expect("configure the isolated graph credential");
        assert_eq!(isolated.port, ISOLATED_FALKOR_PORT);
        let config = FalkorConfig {
            host: isolated.host,
            port: isolated.port,
            password: Some(isolated.password),
        };
        let graph_name = format!(
            "reconcile_fence_{}",
            database.name().expect("private database name")
        );
        let mut graph =
            GraphClient::from_config(&config, &graph_name).expect("connect to the isolated graph");
        let ids: Vec<_> = (0..orphans).map(orphan).collect();
        graph
            .query(
                &format!(
                    "CREATE (:_Entity {{entity_key: 'kept', name: 'Kept', embedding_dim: 3}})
                     -[:MENTIONED_IN]->(:Memory {{memory_id: '{KEPT}'}}),
                     (:_Entity {{entity_key: 'loose', name: 'Loose', embedding_dim: 3}})"
                ),
                None,
            )
            .expect("seed the kept graph nodes");
        graph
            .query(
                &format!("UNWIND {ids:?} AS id CREATE (:Memory {{memory_id: id}})"),
                None,
            )
            .expect("seed the orphaned graph nodes");

        let points = ids.into_iter().chain([KEPT.to_owned()]).collect();
        let script = Arc::new(Script {
            step,
            fired: AtomicBool::new(false),
            database: database.url().to_owned(),
            pool: Arc::clone(&pool),
            points: Arc::new(Mutex::new(points)),
            graph: config,
            graph_name,
        });
        let vectors = VectorStore {
            script: Arc::clone(&script),
            listings: Arc::default(),
            upserts: Arc::default(),
            outage: Arc::default(),
        };
        let (base, vector_server) = serve_vectors(vectors.clone()).await;
        let (graph_port, graph_server) = serve_graph(Arc::clone(&script)).await;
        let (lease, lease_state) = watch::channel(LeaseState::Active);
        let context = context(pool, &script, &base, graph_port, lease_state).await;
        Self {
            context,
            script,
            vectors,
            graph,
            vector_server,
            graph_server,
            _lease: lease,
            _database: database,
        }
    }

    async fn pass(&self) -> Option<Duration> {
        timeout(BUDGET, run_reconcile_fixture(&self.context, None))
            .await
            .expect("the pass ends")
    }

    fn points(&self) -> BTreeSet<String> {
        self.script.points.lock().expect("vector points").clone()
    }

    fn upserts(&self) -> Vec<String> {
        self.vectors.upserts.lock().expect("upserts").clone()
    }

    fn graph_values(&mut self, query: &str) -> BTreeSet<String> {
        self.graph
            .query(query, None)
            .expect("read the isolated graph")
            .iter()
            .map(|row| row["value"].as_str().expect("graph text").to_owned())
            .collect()
    }

    fn nodes(&mut self) -> BTreeSet<String> {
        self.graph_values("MATCH (m:Memory) RETURN m.memory_id AS value")
    }

    fn entities(&mut self) -> BTreeSet<String> {
        self.graph_values("MATCH (e:_Entity) RETURN e.entity_key AS value")
    }

    /// The first orphan's memory asks for a new vector and a new graph node.
    async fn assert_restored_is_queued(&self) {
        let connection = self.script.pool.get().await.expect("read the private pool");
        let row = connection
            .query_one(
                "SELECT vector_needs_reindex, graph_processed, graph_status FROM memories
                 WHERE content = 'Restored'",
                &[],
            )
            .await
            .expect("read the restored memory");
        let queued: (bool, bool, String) = (row.get(0), row.get(1), row.get(2));
        assert_eq!(queued, (true, false, "pending".to_owned()));
    }

    /// The step was reached, so the row did not pass because nothing happened.
    fn assert_changed(&self, case: &str) {
        assert!(self.script.fired.load(Ordering::SeqCst), "{case}");
    }
}

async fn context(
    pool: Arc<Pool>,
    script: &Script,
    base: &str,
    graph_port: u16,
    lease_state: watch::Receiver<LeaseState>,
) -> FamilyContext {
    let snapshot = EmbeddingGenerationSnapshot::read(&pool)
        .await
        .expect("read the private generation");
    let api_base = format!("{base}/v1");
    let settings = json!({
        "databases.falkordb.host": "127.0.0.1",
        "databases.falkordb.port": graph_port,
        "databases.falkordb.password": script.graph.password,
        "databases.falkordb.graph_name": script.graph_name,
        "databases.qdrant.url": base,
        "ai.embeddings.api_base": api_base,
        "ai.embeddings.model": "fence-fixture",
        "ai.embeddings.dim": 3,
    });
    let binding = serving_binding(
        &snapshot,
        CapturedEmbeddingConfig {
            config: EmbeddingConfig {
                api_base,
                model: "fence-fixture".into(),
                api_key: None,
                query_prefix: None,
                timeout_seconds: BUDGET.as_secs(),
            },
            dim: 3,
            revision: snapshot.revision,
        },
        0,
    )
    .expect("bind the private generation");
    // This lease outlives a lost write fence, as the daemon's does until its next renewal.
    let serving = Arc::new(
        EmbeddingGenerationState::new(Arc::clone(&pool)).prepare_serving_lease(
            "5e1f0000-0000-4000-8000-0000000000f1"
                .parse()
                .expect("fixture instance ID"),
            &binding,
            BUDGET * 4,
            0,
        ),
    );
    serving
        .activate()
        .await
        .expect("activate the serving lease");
    let slot = Arc::new(EmbeddingServingSlot::default());
    let capture = slot
        .begin_retarget(&binding)
        .expect("prepare the serving target");
    slot.publish_retarget(capture, binding, serving)
        .expect("publish the serving target");
    let progress = RecoveryProgress::new();
    progress.begin_attempt(1);
    progress.succeed(1, RecoverySlot::MemoryProjectionRepair);
    let mut extensions = Extensions::new();
    extensions.insert(gobby_memory::graph::MaintenanceCoordination::default());
    extensions.insert(progress);
    extensions.insert(RecoveryRegistry::default());
    extensions.insert_shared(slot);
    let (config_publisher, config) = config_channel(ConfigEpoch {
        revision: snapshot.revision,
        active_values: Arc::new(settings.as_object().expect("fixture settings").clone()),
    });
    FamilyContext::new(ContextParts {
        publisher: Arc::new(NoPublisher),
        backend: None,
        lease: Some(lease_state),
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

fn set<const N: usize>(ids: [&str; N]) -> BTreeSet<String> {
    ids.map(str::to_owned).into()
}

/// Two existing rows and 500 more ordered after them. Only the first page should
/// reach the graph when the relay retires the authority before returning its reply.
async fn repair_stage(loss: Option<(Moment, Change)>) -> (Stage, Registration) {
    let mut stage = Stage::new(0, loss).await;
    stage
        .script
        .execute(
            "INSERT INTO memories (id, project_id, content, vector_needs_reindex)
         SELECT ('6e1f0000-0000-4000-8000-' || lpad(n::text, 12, '0'))::uuid,
                '5e1f0000-0000-4000-8000-000000000001', 'Page fixture', false
         FROM generate_series(1, 500) AS n",
        )
        .await;
    let ids: Vec<_> = (1..=500)
        .map(|n| format!("6e1f0000-0000-4000-8000-{n:012}"))
        .collect();
    stage.graph.query(
        &format!("CREATE (:Memory {{memory_id: '{MISSING}'}}),
                         (:_Entity {{entity_key: 'unflagged', project_id: '5e1f0000-0000-4000-8000-000000000001'}})
                  WITH 1 AS ignored
                  UNWIND {ids:?} AS id CREATE (:Memory {{memory_id: id}})"),
        None,
    ).expect("seed both graph pages");
    let family = MemoryFamily::record_fixture();
    RouteFamily::<()>::start(&family, &stage.context)
        .await
        .expect("register memory recovery");
    let registry = stage
        .context
        .extension::<RecoveryRegistry>()
        .expect("recovery registry");
    let step = registry
        .freeze()
        .into_iter()
        .find(|entry| entry.slot == RecoverySlot::MemoryProjectionRepair)
        .expect("scope repair registration");
    (stage, step)
}

async fn repair_scope(stage: &Stage, step: &Registration) -> bool {
    run_scope_repair(stage, step, Some(stage.script.pool.capture_fence())).await
}

async fn run_scope_repair(
    stage: &Stage,
    step: &Registration,
    capture: Option<FenceCapture>,
) -> bool {
    let input = StepInput {
        spawn: SpawnKind::FirstStart,
        restart_horizon_ms: 0,
        drain: None,
        outcome: None,
        barrier: None,
        barrier_complete: None,
    };
    let work = step.step.run(&stage.context, input);
    let result = timeout(BUDGET, async {
        match capture {
            Some(capture) => capture.scope(work).await,
            None => work.await,
        }
    })
    .await
    .expect("scope repair ends");
    result.is_ok()
}

fn unrepaired(stage: &mut Stage) -> (BTreeSet<String>, BTreeSet<String>) {
    let memories = stage.graph_values(
        "MATCH (m:Memory) WHERE NOT exists(m.project_id) RETURN m.memory_id AS value",
    );
    let entities = stage.graph_values(
        "MATCH (e:_Entity) WHERE NOT exists(e.project_id) OR NOT exists(e.is_global) RETURN e.entity_key AS value",
    );
    (memories, entities)
}

#[tokio::test]
async fn scope_repair_stops_between_pages_on_lease_loss() {
    for loss in LOSSES {
        let (mut stage, step) = repair_stage(Some((Moment::GraphRepairPage, loss))).await;
        let succeeded = repair_scope(&stage, &step).await;
        stage.assert_changed("the first repair page reached the graph");
        assert_eq!(
            unrepaired(&mut stage),
            (
                set([
                    "6e1f0000-0000-4000-8000-000000000499",
                    "6e1f0000-0000-4000-8000-000000000500"
                ]),
                set(["kept", "loose", "unflagged"])
            ),
            "{loss:?}: the next page and both entity writes must stay untouched"
        );
        assert!(!succeeded, "{loss:?}: the failed slot must stay closed");
        if !matches!(loss, Change::Regain) {
            stage.script.apply(Change::Regain).await;
        }
        assert!(repair_scope(&stage, &step).await, "{loss:?}: fresh retry");
        assert_eq!(unrepaired(&mut stage), (BTreeSet::new(), BTreeSet::new()));
    }
}

#[tokio::test]
async fn scope_repair_checks_authority_at_each_entity_boundary() {
    for (moment, pending) in [
        (
            Moment::GraphRepairLastPage,
            set(["kept", "loose", "unflagged"]),
        ),
        (Moment::GraphRepairUnscoped, set(["unflagged"])),
        (Moment::GraphRepairUnflagged, BTreeSet::new()),
    ] {
        let (mut stage, step) = repair_stage(Some((moment, Change::Regain))).await;
        let succeeded = repair_scope(&stage, &step).await;
        stage.assert_changed("the relay changed the epoch at the requested boundary");
        assert_eq!(
            unrepaired(&mut stage),
            (BTreeSet::new(), pending),
            "{moment:?}"
        );
        assert!(!succeeded, "{moment:?}: no stale success");
        assert!(repair_scope(&stage, &step).await, "{moment:?}: fresh retry");
        assert_eq!(unrepaired(&mut stage), (BTreeSet::new(), BTreeSet::new()));
    }
}

#[tokio::test]
async fn scope_repair_rechecks_authority_after_a_row_wait() {
    let (mut stage, step) = repair_stage(None).await;
    let before = unrepaired(&mut stage);
    let mut blocker = stage.script.pool.get().await.expect("open row blocker");
    let tx = blocker.transaction().await.expect("begin row blocker");
    let blocker_pid: i32 = tx
        .query_one(
            "SELECT pg_backend_pid() FROM memories WHERE content = 'Kept' FOR UPDATE",
            &[],
        )
        .await
        .expect("lock the first memory")
        .get(0);
    let observer = stage.script.pool.get().await.expect("open wait observer");
    let lose_while_blocked = async {
        timeout(BUDGET / 2, async {
            loop {
                let waiting: bool = observer
                    .query_one(
                        "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                     WHERE datname = current_database() AND $1 = ANY(pg_blocking_pids(pid)))",
                        &[&blocker_pid],
                    )
                    .await
                    .expect("observe the repair row wait")
                    .get(0);
                if waiting {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the repair waited for the locked row");
        stage.script.apply(Change::Regain).await;
        tx.commit().await.expect("release the locked row");
    };
    let (succeeded, ()) = tokio::join!(repair_scope(&stage, &step), lose_while_blocked);
    assert_eq!(
        unrepaired(&mut stage),
        before,
        "the stale first page must not reach the graph"
    );
    assert!(!succeeded, "a blocked writer lost its lease");
    drop(observer);
    drop(blocker);
    assert!(repair_scope(&stage, &step).await);
    assert_eq!(unrepaired(&mut stage), (BTreeSet::new(), BTreeSet::new()));
}

#[tokio::test]
async fn scope_repair_rechecks_authority_after_graph_connection_setup() {
    let (mut stage, step) = repair_stage(Some((Moment::GraphRepairConnect, Change::Regain))).await;
    let before = unrepaired(&mut stage);
    let succeeded = repair_scope(&stage, &step).await;
    stage.assert_changed("the relay changed the epoch during graph connection setup");
    assert_eq!(
        unrepaired(&mut stage),
        before,
        "a stale connection wrote to the graph"
    );
    assert!(!succeeded, "connection setup crossed an authority change");
    assert!(repair_scope(&stage, &step).await, "fresh retry");
    assert_eq!(unrepaired(&mut stage), (BTreeSet::new(), BTreeSet::new()));
}

#[tokio::test]
async fn scope_repair_refuses_a_foreign_capture_without_graph_writes() {
    let (mut stage, step) = repair_stage(None).await;
    let before = unrepaired(&mut stage);
    let foreign = Pool::build(
        stage._database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-memory-foreign-capture-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .expect("build a distinct pool")
    .with_fence(WriteFence::new(DEPLOYMENT, 1));
    let succeeded = run_scope_repair(&stage, &step, Some(foreign.capture_fence())).await;
    assert_eq!(
        unrepaired(&mut stage),
        before,
        "foreign capture wrote to the graph"
    );
    assert!(!succeeded, "foreign capture admitted scope repair");
    assert!(
        repair_scope(&stage, &step).await,
        "matching capture can repair"
    );
    assert_eq!(unrepaired(&mut stage), (BTreeSet::new(), BTreeSet::new()));
}

#[tokio::test]
async fn scope_repair_with_authority_repairs_every_page() {
    for ambient in [false, true] {
        let (mut stage, step) = repair_stage(None).await;
        let capture = ambient.then(|| stage.script.pool.capture_fence());
        assert!(run_scope_repair(&stage, &step, capture).await);
        assert_eq!(unrepaired(&mut stage), (BTreeSet::new(), BTreeSet::new()));
    }
}

#[tokio::test]
async fn a_pass_without_write_authority_does_not_start() {
    for loss in [Some(Change::Supersede), Some(Change::Revoke), None] {
        let case = loss.map_or_else(|| "NeverArmed".to_owned(), |loss| format!("{loss:?}"));
        let fence = loss.map(|_| WriteFence::new(DEPLOYMENT, 1));
        let mut stage = Stage::with_fence(2, None, fence).await;
        stage
            .script
            .execute("UPDATE memories SET vector_needs_reindex = TRUE WHERE content = 'Missing'")
            .await;
        if let Some(loss) = loss {
            stage.script.apply(loss).await;
        }
        let (points, nodes, entities) = (stage.points(), stage.nodes(), stage.entities());

        let delay = stage.pass().await;

        assert_eq!(stage.points(), points, "{case}");
        assert_eq!(stage.nodes(), nodes, "{case}");
        assert_eq!(stage.entities(), entities, "{case}");
        assert_eq!(stage.upserts(), Vec::<String>::new(), "{case}");
        assert_eq!(
            *stage.vectors.listings.lock().expect("listing count"),
            0,
            "{case}"
        );
        assert_eq!(delay, RETRY, "{case}");
    }
}

#[tokio::test]
async fn authority_lost_before_the_first_batch_deletes_nothing() {
    for loss in LOSSES {
        let case = format!("vectors, {loss:?}");
        let mut stage = Stage::new(2, Some((Moment::VectorListing, loss))).await;
        let (points, nodes, entities) = (stage.points(), stage.nodes(), stage.entities());
        let delay = stage.pass().await;
        stage.assert_changed(&case);
        assert_eq!(stage.points(), points, "{case}");
        assert_eq!(stage.upserts(), Vec::<String>::new(), "{case}");
        assert_eq!(stage.nodes(), nodes, "{case}");
        assert_eq!(stage.entities(), entities, "{case}");
        assert_eq!(delay, RETRY, "{case}");

        let case = format!("graph, {loss:?}");
        let mut stage = Stage::new(2, Some((Moment::GraphListing, loss))).await;
        let (nodes, entities) = (stage.nodes(), stage.entities());
        let delay = stage.pass().await;
        stage.assert_changed(&case);
        assert_eq!(stage.nodes(), nodes, "{case}");
        assert_eq!(stage.entities(), entities, "{case}");
        assert_eq!(delay, RETRY, "{case}");
    }
}

#[tokio::test]
async fn authority_lost_between_batches_keeps_the_next_batch() {
    for loss in LOSSES {
        let case = format!("vectors, {loss:?}");
        let mut stage = Stage::new(BATCH + 1, Some((Moment::VectorBatch, loss))).await;
        let (nodes, entities) = (stage.nodes(), stage.entities());
        let delay = stage.pass().await;
        stage.assert_changed(&case);
        assert_eq!(stage.points().len(), 2, "{case}: one orphan and one memory");
        assert_eq!(stage.nodes(), nodes, "{case}");
        assert_eq!(stage.entities(), entities, "{case}");
        assert_eq!(delay, RETRY, "{case}");

        let case = format!("graph, {loss:?}");
        let mut stage = Stage::new(BATCH + 1, Some((Moment::GraphBatch, loss))).await;
        let delay = stage.pass().await;
        stage.assert_changed(&case);
        assert_eq!(stage.nodes().len(), 2, "{case}: one orphan and one memory");
        assert_eq!(stage.entities(), set(["kept", "loose"]), "{case}");
        assert_eq!(delay, RETRY, "{case}");
    }
}

#[tokio::test]
async fn authority_lost_after_the_last_memory_batch_keeps_orphan_entities() {
    for loss in LOSSES {
        let mut stage = Stage::new(2, Some((Moment::GraphBatch, loss))).await;
        let delay = stage.pass().await;
        stage.assert_changed("graph batch");
        assert_eq!(stage.nodes(), set([KEPT]), "{loss:?}");
        assert_eq!(stage.entities(), set(["kept", "loose"]), "{loss:?}");
        assert_eq!(delay, RETRY, "{loss:?}");
    }
}

/// Without orphans no delete is refused, so the check before the refill must stop the pass.
#[tokio::test]
async fn authority_lost_before_the_refill_embeds_nothing() {
    for loss in LOSSES {
        let stage = Stage::new(0, Some((Moment::VectorListing, loss))).await;
        let delay = stage.pass().await;
        stage.assert_changed("vector listing");
        assert_eq!(stage.upserts(), Vec::<String>::new(), "{loss:?}");
        assert_eq!(delay, RETRY, "{loss:?}");
    }
}

/// Without orphans the graph sweep deletes nothing, so only the check before the entity vectors
/// can stop the pass.
#[tokio::test]
async fn authority_lost_before_the_entity_vectors_writes_none() {
    for loss in LOSSES {
        let mut stage = Stage::new(0, Some((Moment::GraphListing, loss))).await;
        stage
            .graph
            .query(
                "MATCH (e:_Entity {entity_key: 'kept'}) REMOVE e.embedding_dim",
                None,
            )
            .expect("make the kept entity need a vector");
        let delay = stage.pass().await;
        stage.assert_changed("graph listing");
        let without_vector = stage.graph_values(
            "MATCH (e:_Entity) WHERE e.embedding_dim IS NULL RETURN e.entity_key AS value",
        );
        assert_eq!(without_vector, set(["kept"]), "{loss:?}");
        assert_eq!(delay, RETRY, "{loss:?}");
    }
}

#[tokio::test]
async fn authority_regained_during_the_pass_does_not_resume_it() {
    let mut stage = Stage::new(2, Some((Moment::VectorListing, Change::Regain))).await;
    let (points, nodes, entities) = (stage.points(), stage.nodes(), stage.entities());
    let delay = stage.pass().await;
    stage.assert_changed("vector listing");
    assert_eq!(stage.points(), points);
    assert_eq!(stage.upserts(), Vec::<String>::new());
    assert_eq!(stage.nodes(), nodes);
    assert_eq!(stage.entities(), entities);
    assert_eq!(delay, RETRY);
}

#[tokio::test]
async fn a_memory_restored_during_a_delete_is_queued_again() {
    for moment in [Moment::VectorDelete, Moment::GraphDelete] {
        let stage = Stage::new(2, Some((moment, Change::RestoreOrphan))).await;
        let delay = stage.pass().await;
        stage.assert_changed(&format!("{moment:?}"));
        stage.assert_restored_is_queued().await;
        assert_eq!(delay, DAY, "{moment:?}");
    }
}

/// Passes before the fix as well: a hidden memory does not keep its projections.
#[tokio::test]
async fn a_hidden_memory_loses_its_vector_and_graph_node() {
    let mut stage = Stage::new(2, None).await;
    stage.script.execute(HIDE_ORPHAN).await;
    let delay = stage.pass().await;
    assert_eq!(stage.points(), set([KEPT, MISSING]));
    assert_eq!(stage.nodes(), set([KEPT]));
    assert_eq!(delay, DAY);
}

#[tokio::test]
async fn a_memory_created_during_the_pass_keeps_its_vector() {
    let stage = Stage::new(2, Some((Moment::VectorListing, Change::CreateWithVector))).await;
    let delay = stage.pass().await;
    stage.assert_changed("vector listing");
    assert_eq!(
        stage.points(),
        set([KEPT, MISSING, CREATED]),
        "the new memory stays and both true orphans go"
    );
    assert_eq!(delay, DAY);
}

#[tokio::test]
async fn a_memory_created_during_the_pass_keeps_its_graph_node() {
    let mut stage = Stage::new(2, Some((Moment::GraphListing, Change::CreateWithNode))).await;
    let delay = stage.pass().await;
    stage.assert_changed("graph listing");
    assert_eq!(
        stage.nodes(),
        set([KEPT, CREATED]),
        "the new memory stays and both true orphans go"
    );
    assert_eq!(stage.entities(), set(["kept", "created"]));
    assert_eq!(delay, DAY);
}

#[tokio::test]
async fn the_current_owner_removes_confirmed_orphans_in_every_batch() {
    let mut stage = Stage::new(BATCH + 1, None).await;
    let delay = stage.pass().await;
    assert_eq!(stage.points(), set([KEPT, MISSING]));
    assert_eq!(stage.upserts(), [MISSING]);
    assert_eq!(stage.nodes(), set([KEPT]));
    assert_eq!(stage.entities(), set(["kept"]));
    assert_eq!(delay, DAY);
}

struct Capture(Mutex<Vec<String>>);

static CAPTURE: Capture = Capture(Mutex::new(Vec::new()));

impl log::Log for Capture {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        if record.target().starts_with("gobby_memory") {
            self.0
                .lock()
                .expect("captured lines")
                .push(record.args().to_string());
        }
    }

    fn flush(&self) {}
}

/// A store error can name an address, so each failure logs fixed text. Needs its own process, as
/// nextest gives every test.
#[tokio::test]
async fn a_failed_pass_logs_fixed_text() {
    log::set_logger(&CAPTURE).expect("install the capturing logger");
    log::set_max_level(log::LevelFilter::Warn);
    let stage = Stage::new(2, None).await;
    stage.vectors.outage.store(true, Ordering::SeqCst);
    stage.graph_server.abort();
    assert_eq!(stage.pass().await, RETRY);
    stage
        .script
        .execute("ALTER TABLE memories RENAME TO unavailable_memories")
        .await;
    assert_eq!(stage.pass().await, RETRY);
    assert_eq!(
        *CAPTURE.0.lock().expect("captured lines"),
        [
            "Vector reconciliation failed",
            "Memory graph reconciliation failed",
            "Graph entity vector repair failed",
            "Memory reconciliation pass failed",
        ]
    );
}
