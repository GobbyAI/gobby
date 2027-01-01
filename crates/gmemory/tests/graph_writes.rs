//! Dormant graph mutation contracts on isolated stores and synthetic generation.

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
    body::{Body, to_bytes},
    http::{HeaderMap, Method, Request, StatusCode},
    routing::post,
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
        EmbeddingServingSlot, serving_binding,
    },
    falkor::{GraphClient, escape_string},
    family::{
        ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, FramePublisher,
        PublishRefused, config_channel,
    },
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    route_family::{BoxFut, RouteFamily},
    schema::{SchemaRunner, schema_identity},
    write_fence::WriteFence,
};
use gobby_memory::{
    MemoryFamily,
    graph::{
        GraphQueue, MaintenanceCoordination, maintenance_queue_fixture, maintenance_tool_fixture,
        render_prompt_fixture,
    },
};
use gobby_runtime::{config::ActiveState, secrets::SecretError};
use gobby_test_support::{
    database::{RunDatabase, start_migrated_run_database},
    hub_guard::{check_test_hub, database_url_for_tests},
};
use serde_json::{Value, json};
use tokio::{
    net::TcpListener,
    sync::{Notify, watch},
    task::JoinHandle,
    time::{interval, timeout},
};
use tower::ServiceExt;

#[path = "graph_writes/held_graph_reply.rs"]
mod held_graph_reply;

const PROJECT: &str = "ab100000-0000-4000-8000-000000000001";
const OTHER_PROJECT: &str = "ab100000-0000-4000-8000-000000000002";
const LIVE: &str = "ab100000-0000-4000-8000-000000000010";
const OTHER: &str = "ab100000-0000-4000-8000-000000000020";
const MATCHING_SYMBOL: &str = "ab100000-0000-4000-8000-000000000030";
const BELOW_THRESHOLD: &str = "ab100000-0000-4000-8000-000000000040";
const REBUILD: &str = "/api/memories/graph/rebuild";
const STATUS: &str = "/api/memories/graph/rebuild/status";
const CLEAR: &str = "/api/memories/graph/clear";
const RECONCILE: &str = "/api/memories/reconcile";
const DEPLOYMENT: &str = "
    INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
    VALUES ('graph-write-fixture', 1, 'fixture');";
const BUDGET: Duration = Duration::from_secs(10);
const SYNTHETIC: &str = include_str!("fixtures/mem2/graph_writes.json");
const EMPTY_REBUILD: &str =
    include_str!("../../../tests/contracts/v3/memory_graph_rebuild_ok.json");
const ABSENT_JOB: &str =
    include_str!("../../../tests/contracts/v3/memory_graph_rebuild_status_absent_job.json");

struct NoPublisher;

impl FramePublisher for NoPublisher {
    fn publish_frames(&self, _: &Value, _: Vec<String>) -> Result<(), PublishRefused> {
        panic!("graph fixtures do not publish frames")
    }
}

struct NoSecrets;

impl SecretSource for NoSecrets {
    fn open_sealed<'a>(
        &'a self,
        _: &'a str,
        _: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        panic!("synthetic endpoints are keyless")
    }

    fn secret<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        Box::pin(async { Ok(None) })
    }
}

#[derive(Default)]
struct Generator {
    replies: Mutex<VecDeque<Result<String, TransportError>>>,
    requests: Mutex<Vec<Value>>,
    gate: Option<Arc<GenerationGate>>,
}

#[derive(Default)]
struct GenerationGate {
    entered: Notify,
    release: Notify,
}

impl AiHost for Generator {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        Box::pin(async move {
            let body: Value =
                serde_json::from_slice(&request.body).expect("generation request JSON");
            let is_first = {
                let mut requests = self.requests.lock().expect("generation calls");
                requests.push(body);
                requests.len() == 1
            };
            if let Some(gate) = self.gate.as_ref().filter(|_| is_first) {
                gate.entered.notify_one();
                gate.release.notified().await;
            }
            let content = self
                .replies
                .lock()
                .expect("generation replies")
                .pop_front()
                .expect("unexpected generation call")?;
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
        panic!("all fixture generation must use the synthetic endpoint")
    }

    fn which(&self, _: &str) -> Option<PathBuf> {
        None
    }

    fn jitter(&self, low: f64, _: f64) -> f64 {
        low
    }
}

fn generation_config() -> Value {
    json!({
        "memory.kg.max_rebuild_concurrency": 1,
        "memory.kg.candidates": ["endpoint:fixture-json/fixture-first", "endpoint:fixture-next/fixture-next"],
        "ai.generation.endpoints.fixture-json.api_base": "http://127.0.0.1:9/v1",
        "ai.generation.endpoints.fixture-json.model": "fixture-first",
        "ai.generation.endpoints.fixture-json.protocol": "openai-compatible",
        "ai.generation.endpoints.fixture-next.api_base": "http://127.0.0.1:9/v1",
        "ai.generation.endpoints.fixture-next.model": "fixture-next",
        "ai.generation.endpoints.fixture-next.protocol": "openai-compatible"
    })
}

fn ai_state(config: &Value, host: Arc<Generator>) -> Arc<AiState> {
    let document = serde_json::from_value(json!({
        "active_values": config,
        "active_bindings": {},
        "desired_values": {},
        "desired_bindings": {},
        "desired_overrides": {},
        "pending_restart_keys": [],
        "failed_live_keys": {}
    }))
    .expect("synthetic active settings");
    let config = AiConfigSnapshot::from_active(
        ActiveState {
            revision: 0,
            document,
        },
        "memory-graph-test",
    )
    .expect("synthetic endpoint snapshot");
    let (_, config) = watch::channel(Some(Arc::new(config)));
    AiState::new(config, Arc::new(NoSecrets), host)
}

struct Fixture {
    router: Router,
    queue: GraphQueue,
    context: FamilyContext,
    pool: Arc<Pool>,
    graph: GraphClient,
    generator: Arc<Generator>,
    _vectors: Option<VectorFixture>,
    _database: RunDatabase,
}

struct VectorFixture {
    base: String,
    server: JoinHandle<()>,
}

impl VectorFixture {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind synthetic embeddings");
        let base = format!(
            "http://{}",
            listener.local_addr().expect("embedding fixture address")
        );
        let router = Router::new()
            .route("/v1/embeddings", post(|| async {
                Json(json!({"data": [{"index": 0, "embedding": [1.0, 0.0, 0.0]}]}))
            }))
            .route("/collections/{collection}/points/scroll", post(|| async {
                Json(json!({"result": {"points": [{"id": LIVE}, {"id": OTHER}], "next_page_offset": null}}))
            }))
            .route(&format!("/collections/code_symbols_{PROJECT}/points/search"), post(|| async {
                Json(json!({"result": [{"id": MATCHING_SYMBOL, "score": 0.82}, {"id": BELOW_THRESHOLD, "score": 0.81}]}))
            }));
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("serve synthetic embeddings");
        });
        Self { base, server }
    }

    async fn configure(
        &self,
        pool: &Arc<Pool>,
        values: &mut Value,
    ) -> (Arc<EmbeddingServingSlot>, i64) {
        let snapshot = EmbeddingGenerationSnapshot::read(pool)
            .await
            .expect("read embedding snapshot");
        let api_base = format!("{}/v1", self.base);
        values["databases.qdrant.url"] = json!(self.base);
        values["ai.embeddings.api_base"] = json!(api_base);
        values["ai.embeddings.model"] = json!("fixture-embedding");
        values["ai.embeddings.dim"] = json!(3);
        let binding = serving_binding(
            &snapshot,
            CapturedEmbeddingConfig {
                config: EmbeddingConfig {
                    api_base,
                    model: "fixture-embedding".into(),
                    api_key: None,
                    query_prefix: None,
                    timeout_seconds: BUDGET.as_secs(),
                },
                dim: 3,
                revision: snapshot.revision,
            },
            0,
        )
        .expect("bind isolated embedding generation");
        let lease = Arc::new(
            EmbeddingGenerationState::new(Arc::clone(pool)).prepare_serving_lease(
                "ab100000-0000-4000-8000-000000000003"
                    .parse()
                    .expect("fixture instance ID"),
                &binding,
                BUDGET * 4,
                0,
            ),
        );
        lease
            .activate()
            .await
            .expect("activate isolated serving lease");
        let slot = Arc::new(EmbeddingServingSlot::default());
        let capture = slot
            .begin_retarget(&binding)
            .expect("prepare fixture retarget");
        slot.publish_retarget(capture, binding, lease)
            .expect("publish fixture generation");
        (slot, snapshot.revision)
    }
}

impl Drop for VectorFixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Fixture {
    async fn new(
        replies: impl IntoIterator<Item = Value>,
        gate: Option<Arc<GenerationGate>>,
        vectors: Option<VectorFixture>,
    ) -> Self {
        Self::with_pool(replies, gate, vectors, 4, Duration::from_secs(2)).await
    }

    async fn with_pool(
        replies: impl IntoIterator<Item = Value>,
        gate: Option<Arc<GenerationGate>>,
        vectors: Option<VectorFixture>,
        max_size: usize,
        acquire_timeout: Duration,
    ) -> Self {
        let database = tokio::task::spawn_blocking(|| {
            let url = database_url_for_tests().expect("set the isolated test hub URL");
            let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
                .expect("connect to the isolated test hub");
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
            .expect("clone migrated database for graph writes");
            connect_readwrite_without_grant(database.url())
                .expect("connect to the isolated database")
                .batch_execute(DEPLOYMENT)
                .expect("seed the current deployment");
            database
        })
        .await
        .expect("join database fixture");
        let pool = Arc::new(
            Pool::build(
                database.url(),
                PoolSettings {
                    max_size,
                    application_name: "gobby-gdaemon-memory-graph-write-test".into(),
                    acquire_timeout,
                },
            )
            .expect("build isolated memory pool")
            .with_fence(WriteFence::new("graph-write-fixture", 1)),
        );
        let host = std::env::var("GOBBY_TEST_FALKOR_HOST").expect("set the isolated graph host");
        let port = std::env::var("GOBBY_TEST_FALKOR_PORT")
            .expect("set the isolated graph port")
            .parse::<u16>()
            .expect("valid graph port");
        assert_eq!((host.as_str(), port), ("127.0.0.1", 26379));
        let password =
            std::env::var("GOBBY_TEST_FALKOR_PASSWORD").expect("set isolated graph credentials");
        let graph_name = format!(
            "mem2_write_{}",
            database.name().expect("isolated database name")
        );
        let graph_config = FalkorConfig {
            host: host.clone(),
            port,
            password: Some(password.clone()),
        };
        let mut graph =
            GraphClient::from_config(&graph_config, &graph_name).expect("connect private graph");
        graph
            .query("RETURN 1 AS value", None)
            .expect("initialize private graph");
        let generator = Arc::new(Generator {
            replies: Mutex::new(
                replies
                    .into_iter()
                    .map(|reply| Ok(reply.to_string()))
                    .collect(),
            ),
            gate,
            ..Generator::default()
        });
        let mut values = generation_config();
        let mut extensions = Extensions::new();
        let state = ai_state(&values, Arc::clone(&generator));
        extensions.insert(gobby_memory::serve_handles::GraphGeneration(Arc::new(
            gobby_ai::llm::TextGenerationService::new(Arc::clone(&state)),
        )));
        extensions.insert(state);
        extensions.insert(MaintenanceCoordination::default());
        let revision = if let Some(vectors) = &vectors {
            let (slot, revision) = vectors.configure(&pool, &mut values).await;
            extensions.insert_shared(slot);
            revision
        } else {
            0
        };
        values["databases.falkordb.host"] = json!(host);
        values["databases.falkordb.port"] = json!(port);
        values["databases.falkordb.password"] = json!(password);
        values["databases.falkordb.graph_name"] = json!(graph_name);
        values["databases.falkordb.graph_search"] = json!(true);
        let (config_publisher, config) = config_channel(ConfigEpoch {
            revision,
            active_values: Arc::new(values.as_object().expect("fixture settings").clone()),
        });
        let context = FamilyContext::new(ContextParts {
            publisher: Arc::new(NoPublisher),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(Arc::clone(&pool)),
            config,
            home: PathBuf::new(),
            degraded: DegradedServices::default(),
            config_publisher,
            startup: None,
            extensions,
        });
        let (router, queue) =
            maintenance_queue_fixture(&context).expect("graph maintenance fixture");
        Self {
            router,
            queue,
            context,
            pool,
            graph,
            generator,
            _vectors: vectors,
            _database: database,
        }
    }

    async fn seed(&self, cases: &Value, unsupported: bool) {
        self.seed_memories(cases).await;
        self.seed_prompts(cases, unsupported).await;
    }

    async fn seed_memories(&self, cases: &Value) {
        let db = self.pool.get().await.expect("fixture database connection");
        let content = cases["content"].as_str().expect("synthetic memory text");
        for (project, memory, name) in [
            (PROJECT, LIVE, "Graph fixture"),
            (OTHER_PROJECT, OTHER, "Unrelated graph fixture"),
        ] {
            db.execute(
                "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $2)",
                &[&project, &name],
            )
            .await
            .expect("seed fixture project");
            db.execute(
                "INSERT INTO memories (id, project_id, content, rationale) VALUES ($1::text::uuid, $2::text::uuid, $3, 'Synthetic graph test')",
                &[&memory, &project, &content],
            ).await.expect("seed fixture memory");
        }
    }

    async fn seed_prompts(&self, cases: &Value, unsupported: bool) {
        let db = self.pool.get().await.expect("fixture database connection");
        for prompt in cases["prompts"].as_array().expect("synthetic prompt cases") {
            let path = prompt["path"].as_str().expect("prompt path");
            let body = if unsupported && path == "memory/extract_relations" {
                cases["unsupported_template"]
                    .as_str()
                    .expect("unsupported template")
            } else {
                prompt["body"].as_str().expect("synthetic template")
            };
            let variables = prompt["variables"].to_string();
            db.execute(
                "INSERT INTO prompts (id, name, content, variables, scope) VALUES (gen_random_uuid(), $1, $2, $3::text::jsonb, 'global')",
                &[&path, &body, &variables],
            ).await.expect("seed synthetic template");
        }
    }

    async fn processed(&self, memory: &str) -> bool {
        let db = self.pool.get().await.expect("fixture database connection");
        db.query_one(
            "SELECT graph_processed FROM memories WHERE id = $1::text::uuid",
            &[&memory],
        )
        .await
        .expect("read fixture graph state")
        .get(0)
    }

    fn mentions(&mut self) -> i64 {
        self.graph
            .query(
                "MATCH (e:_Entity)-[r:MENTIONED_IN]->(m:Memory) RETURN count(r) AS count",
                None,
            )
            .expect("read fixture graph")[0]["count"]
            .as_i64()
            .expect("graph count")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Err(error) = self.graph.delete_graph()
            && !std::thread::panicking()
        {
            panic!("drop isolated graph: {error}");
        }
    }
}

async fn request(fixture: &Fixture, method: Method, uri: &str) -> (StatusCode, Value) {
    graph_request(&fixture.router, method, uri).await
}

async fn graph_request(router: &Router, method: Method, uri: &str) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .extension(Admission::Admitted(Caller::BreakGlass))
        .body(Body::empty())
        .expect("build graph fixture request");
    let response = timeout(BUDGET, router.clone().oneshot(request))
        .await
        .expect("graph fixture response deadline")
        .expect("graph fixture response");
    let (parts, body) = response.into_parts();
    let bytes = to_bytes(body, 64 * 1024)
        .await
        .expect("read bounded fixture response");
    (
        parts.status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn cases() -> Value {
    serde_json::from_str(SYNTHETIC).expect("synthetic graph cases")
}

#[tokio::test]
async fn graph_rebuild_matches_python() {
    let cases = cases();
    let gate = Arc::new(GenerationGate::default());
    let fixture = Fixture::new([json!({"entities": []})], Some(Arc::clone(&gate)), None).await;
    fixture.seed_prompts(&cases, false).await;
    let empty: Value = serde_json::from_str(EMPTY_REBUILD).expect("Python empty rebuild recording");
    let (status, body) = request(&fixture, Method::POST, REBUILD).await;
    assert_eq!(status, StatusCode::OK, "empty foreground rebuild: {body}");
    assert_eq!(body, empty["response"]["body"]);

    fixture.seed_memories(&cases).await;
    let uri = format!("{REBUILD}?project_id={PROJECT}&background=true");
    let (status, started) = request(&fixture, Method::POST, &uri).await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "background rebuild: {started}"
    );
    assert_eq!(started["started"], true);
    timeout(BUDGET, gate.entered.notified())
        .await
        .expect("rebuild enters extraction");
    let (status, coalesced) = request(&fixture, Method::POST, &uri).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let job_id = started["job_id"].as_str().expect("started job ID");
    assert_eq!(coalesced["job_id"], job_id);
    assert!(!fixture.processed(LIVE).await);
    assert!(fixture.processed(OTHER).await);
    assert_eq!(fixture.queue.run_once().await.expect("queue pass"), 0);

    gate.release.notify_one();

    let job_uri = format!("{STATUS}?job_id={job_id}");
    let completed = timeout(BUDGET, async {
        let mut poll = interval(Duration::from_millis(20));
        loop {
            poll.tick().await;
            let (status, snapshot) = request(&fixture, Method::GET, &job_uri).await;
            assert_eq!(status, StatusCode::OK, "look up active job: {snapshot}");
            match snapshot["status"].as_str() {
                Some("completed") => break snapshot,
                Some("running") => {}
                _ => panic!("unexpected rebuild progress: {snapshot}"),
            }
        }
    })
    .await
    .expect("background rebuild completes");
    assert_eq!(completed["memories_marked_processed"], 1);
    assert!(fixture.processed(LIVE).await);

    let absent: Value = serde_json::from_str(ABSENT_JOB).expect("Python absent job recording");
    let missing_id = absent["request"]["query"]["job_id"]
        .as_str()
        .expect("absent job ID");
    let (status, body) = request(
        &fixture,
        Method::GET,
        &format!("{STATUS}?job_id={missing_id}"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, absent["response"]["body"]);

    let (status, body) = request(
        &fixture,
        Method::POST,
        &format!("{CLEAR}?project_id={PROJECT}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "project clear: {body}");
    assert_eq!(body["memories_marked_pending"], 1);
    assert!(!fixture.processed(LIVE).await);
    assert!(fixture.processed(OTHER).await);
    drop(fixture);

    let gate = Arc::new(GenerationGate::default());
    let cancelled = Fixture::new([json!({"entities": []})], Some(Arc::clone(&gate)), None).await;
    cancelled.seed(&cases, false).await;
    let (peer, _) = maintenance_queue_fixture(&cancelled.context).expect("second router");
    let uri = format!("{REBUILD}?project_id={PROJECT}");
    {
        let mut attempt = std::pin::pin!(request(&cancelled, Method::POST, &uri));
        tokio::select! {
            result = &mut attempt => panic!("foreground rebuild ended before cancellation: {result:?}"),
            entered = timeout(BUDGET, gate.entered.notified()) => {
                entered.expect("foreground rebuild enters extraction");
            }
        }
    }
    assert!(
        !cancelled.processed(LIVE).await,
        "abandoned extraction stays pending"
    );
    let (status, result) = graph_request(&peer, Method::POST, &uri).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "cancelled rebuild releases its reservation: {result}"
    );
    assert_eq!(result["memories_marked_processed"], 1);
    assert!(cancelled.processed(LIVE).await);
}

#[tokio::test]
async fn graph_rebuild_losing_its_lease_cannot_publish_extraction() {
    let cases = cases();
    let gate = Arc::new(GenerationGate::default());
    let mut fixture = Fixture::new(
        [cases["entities"].clone(), cases["relations"].clone()],
        Some(Arc::clone(&gate)),
        None,
    )
    .await;
    fixture.seed(&cases, false).await;
    let router = fixture.router.clone();
    let run = tokio::spawn(async move {
        graph_request(
            &router,
            Method::POST,
            &format!("{REBUILD}?project_id={PROJECT}"),
        )
        .await
    });
    timeout(BUDGET, gate.entered.notified())
        .await
        .expect("rebuild enters extraction");
    assert!(!fixture.processed(LIVE).await);
    let graph_before = fixture
        .graph
        .query("MATCH (n) RETURN count(n) AS nodes", None)
        .expect("read the graph before revoking the lease");
    fixture.pool.revoke_fence();
    gate.release.notify_one();

    let (status, report) = timeout(BUDGET, run)
        .await
        .expect("rebuild finishes after lease loss")
        .expect("join rebuild request");
    assert!(
        !status.is_success() || report["memories_marked_processed"] == 0,
        "{status}: {report}"
    );
    assert!(!fixture.processed(LIVE).await);
    assert!(fixture.processed(OTHER).await);
    assert_eq!(fixture.mentions(), 0);
    assert_eq!(
        fixture
            .graph
            .query("MATCH (n) RETURN count(n) AS nodes", None)
            .expect("read the graph after revoking the lease"),
        graph_before
    );
}

#[tokio::test]
async fn graph_rebuild_selects_only_owned_memories_for_a_project() {
    assert_eq!(
        rebuild_inputs(&format!("{REBUILD}?project_id={PROJECT}")).await,
        ["Newest private fixture", "Older private fixture"].map(extraction_prompt),
    );
}

#[tokio::test]
async fn graph_rebuild_orders_all_projects_like_python() {
    assert_eq!(
        rebuild_inputs(REBUILD).await,
        [
            "Newest private fixture",
            "Older private fixture",
            "Foreign global fixture",
        ]
        .map(extraction_prompt),
    );
}

fn extraction_prompt(content: &str) -> String {
    format!("Synthetic entities: {}", json!(content))
}

async fn rebuild_inputs(uri: &str) -> Vec<String> {
    let fixture = Fixture::new((0..3).map(|_| json!({"entities": []})), None, None).await;
    fixture.seed(&cases(), false).await;
    let db = fixture
        .pool
        .get()
        .await
        .expect("fixture database connection");
    db.execute(
        "UPDATE memories SET content = 'Older private fixture',
             created_at = '2026-01-02', updated_at = '2026-02-01'
         WHERE id = $1::text::uuid",
        &[&LIVE],
    )
    .await
    .expect("set the older private memory's timestamps");
    db.execute(
        "UPDATE memories SET content = 'Foreign global fixture', is_global = true,
             created_at = '2026-01-03', updated_at = '2026-02-03'
         WHERE id = $1::text::uuid",
        &[&OTHER],
    )
    .await
    .expect("set the foreign global memory's timestamps");
    db.execute(
        "INSERT INTO memories (id, project_id, content, rationale, created_at, updated_at)
         VALUES (gen_random_uuid(), $1::text::uuid, 'Newest private fixture', 'Synthetic graph test',
                 '2026-01-01', '2026-02-02')",
        &[&PROJECT],
    )
    .await
    .expect("seed the newer private memory");
    drop(db);

    let (status, body) = request(&fixture, Method::POST, uri).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["success"], true, "{body}");
    let calls = fixture.generator.requests.lock().expect("generation calls");
    calls
        .iter()
        .map(|call| {
            call["messages"]
                .as_array()
                .expect("generation messages")
                .iter()
                .find(|message| message["role"] == "user")
                .expect("user prompt")["content"]
                .as_str()
                .expect("rendered extraction prompt")
                .to_owned()
        })
        .collect()
}

#[tokio::test]
async fn graph_rebuild_job_is_shared_only_within_one_context() {
    let gate = Arc::new(GenerationGate::default());
    let fixture = Fixture::new(
        [json!({"entities": []}), json!({"entities": []})],
        Some(Arc::clone(&gate)),
        None,
    )
    .await;
    fixture.seed(&cases(), false).await;
    let independent = Fixture::new([json!({"entities": []})], None, None).await;
    independent.seed(&cases(), false).await;
    let (peer, _) = maintenance_queue_fixture(&fixture.context).expect("second router");
    let uri = format!("{REBUILD}?project_id={PROJECT}");
    let mut rebuild = std::pin::pin!(request(&fixture, Method::POST, &uri));
    tokio::select! {
        result = &mut rebuild => panic!("rebuild ended before extraction: {result:?}"),
        entered = timeout(BUDGET, gate.entered.notified()) => entered.expect("rebuild entered extraction"),
    }

    let (_, active) = request(&fixture, Method::GET, STATUS).await;
    let job_id = active["job_id"].as_str().expect("active rebuild job ID");
    let job_uri = format!("{STATUS}?job_id={job_id}");
    let (peer_status, peer_job) = graph_request(&peer, Method::GET, &job_uri).await;
    let (coalesced_status, coalesced) = graph_request(&peer, Method::POST, &uri).await;
    let (independent_status, independent_result) = request(&independent, Method::POST, &uri).await;

    gate.release.notify_one();
    assert_eq!(rebuild.await.0, StatusCode::OK);
    assert_eq!(independent_status, StatusCode::OK, "{independent_result}");
    assert_eq!(independent_result["memories_marked_processed"], 1);
    assert_eq!(peer_status, StatusCode::OK, "{peer_job}");
    assert_eq!(peer_job["job_id"], job_id);
    assert_eq!(coalesced_status, StatusCode::ACCEPTED, "{coalesced}");
    assert_eq!(coalesced["job_id"], job_id);
    let (_, completed) = graph_request(&peer, Method::GET, &job_uri).await;
    assert_eq!(completed["status"], "completed");
}

#[tokio::test]
async fn graph_tool_rebuild_waits_for_http_graph_write() {
    let gate = Arc::new(GenerationGate::default());
    let fixture = Fixture::new(
        [json!({"entities": []}), json!({"entities": []})],
        Some(Arc::clone(&gate)),
        None,
    )
    .await;
    fixture.seed(&cases(), false).await;
    let uri = format!("{REBUILD}?project_id={PROJECT}");
    let mut rebuild = std::pin::pin!(request(&fixture, Method::POST, &uri));
    tokio::select! {
        result = &mut rebuild => panic!("rebuild ended before extraction: {result:?}"),
        entered = timeout(BUDGET, gate.entered.notified()) => entered.expect("rebuild entered extraction"),
    }

    let arguments = json!({"project_id": OTHER_PROJECT, "limit": 1});
    let mut tool = std::pin::pin!(maintenance_tool_fixture(
        &fixture.context,
        "rebuild_knowledge_graph",
        &arguments,
    ));
    let early = timeout(Duration::from_millis(500), &mut tool).await;
    gate.release.notify_one();
    assert_eq!(rebuild.await.0, StatusCode::OK);
    assert!(
        early.is_err(),
        "MCP rebuild finished during HTTP extraction: {early:?}"
    );
    let result = timeout(BUDGET, tool)
        .await
        .expect("MCP rebuild acquires graph exclusion")
        .expect("MCP rebuild fixture");
    assert_eq!(result["success"], true, "{result}");
    assert_eq!(result["result"]["memories_marked_processed"], 1);
    assert!(fixture.processed(OTHER).await);
}

#[tokio::test]
async fn graph_reconcile_waits_for_http_graph_write() {
    let gate = Arc::new(GenerationGate::default());
    let mut fixture = Fixture::new([json!({"entities": []})], Some(Arc::clone(&gate)), None).await;
    fixture.seed(&cases(), false).await;
    fixture
        .graph
        .query("CREATE (:Memory {memory_id: 'fixture-orphan'})", None)
        .expect("seed a graph node absent from storage");
    let (peer, _) = maintenance_queue_fixture(&fixture.context).expect("second router");
    let uri = format!("{REBUILD}?project_id={PROJECT}");
    let mut rebuild = std::pin::pin!(request(&fixture, Method::POST, &uri));
    tokio::select! {
        result = &mut rebuild => panic!("rebuild ended before extraction: {result:?}"),
        entered = timeout(BUDGET, gate.entered.notified()) => entered.expect("rebuild entered extraction"),
    }

    let mut reconcile = std::pin::pin!(graph_request(&peer, Method::POST, RECONCILE));
    let early = timeout(Duration::from_millis(500), &mut reconcile).await;
    gate.release.notify_one();
    assert_eq!(rebuild.await.0, StatusCode::OK);
    assert!(
        early.is_err(),
        "reconcile finished during HTTP extraction: {early:?}"
    );
    let (status, result) = timeout(BUDGET, reconcile)
        .await
        .expect("reconcile acquires graph exclusion");
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["falkordb"]["orphan_memories_deleted"], 1);
}

#[tokio::test]
async fn graph_clear_waits_for_inflight_queue_write() {
    let gate = Arc::new(GenerationGate::default());
    let queued = Fixture::new([json!({"entities": []})], Some(Arc::clone(&gate)), None).await;
    queued.seed(&cases(), false).await;
    {
        let db = queued
            .pool
            .get()
            .await
            .expect("fixture database connection");
        db.execute("UPDATE memories SET graph_processed = false, graph_status = 'pending' WHERE id = $1::text::uuid", &[&LIVE])
            .await.expect("queue the fixture memory");
    }
    let queue = queued.queue.run_once();
    tokio::pin!(queue);
    tokio::select! {
        result = &mut queue => panic!("queue pass ended before the model gate: {result:?}"),
        entered = timeout(BUDGET, gate.entered.notified()) => entered.expect("queue entered generation"),
    }
    let clear_uri = format!("{CLEAR}?project_id={PROJECT}");
    let clear = request(&queued, Method::POST, &clear_uri);
    tokio::pin!(clear);
    assert!(
        timeout(Duration::from_millis(20), &mut clear)
            .await
            .is_err()
    );
    gate.release.notify_one();
    assert_eq!(
        timeout(BUDGET, &mut queue)
            .await
            .expect("queue completes")
            .expect("queue pass"),
        1
    );
    assert_eq!(
        timeout(BUDGET, &mut clear)
            .await
            .expect("clear acquires exclusion")
            .0,
        StatusCode::OK
    );
    assert!(
        !queued.processed(LIVE).await,
        "clear follows the queue's last durable status write"
    );
}

#[tokio::test]
async fn default_pool_serves_records_during_graph_queue_write() {
    let cases = cases();
    let mut fixture = Fixture::with_pool(
        [cases["entities"].clone(), cases["relations"].clone()],
        None,
        None,
        2,
        BUDGET,
    )
    .await;
    fixture.seed(&cases, false).await;
    {
        let db = fixture
            .pool
            .get()
            .await
            .expect("fixture database connection");
        db.execute(
            "UPDATE memories SET graph_processed = id <> $1::text::uuid,
                graph_status = CASE WHEN id = $1::text::uuid THEN 'pending' ELSE 'completed' END",
            &[&LIVE],
        )
        .await
        .expect("queue only the live fixture memory");
    }
    assert_eq!(fixture.mentions(), 0);
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("private graph relay");
    let mut epoch = fixture.context.config_epoch();
    let config = Arc::make_mut(&mut epoch.active_values);
    let upstream = u16::try_from(
        config["databases.falkordb.port"]
            .as_u64()
            .expect("test graph port"),
    )
    .expect("test graph port fits u16");
    config.insert(
        "databases.falkordb.port".into(),
        json!(listener.local_addr().unwrap().port()),
    );
    epoch.revision = 1;
    assert!(
        fixture
            .context
            .config_publisher()
            .reload(|| async { Ok::<_, std::convert::Infallible>(epoch) })
            .await
            .expect("publish graph relay")
    );
    let family = MemoryFamily::serve_records(true);
    let family: &dyn RouteFamily<()> = &family;
    family
        .start(&fixture.context)
        .await
        .expect("start native Memory records");
    let router = family.router();
    let uri = format!("/api/memories/{OTHER}?project_id={OTHER_PROJECT}");
    let entered = Notify::new();
    let release = Notify::new();
    let exercise = async {
        let queue = fixture.queue.run_once();
        tokio::pin!(queue);
        tokio::select! {
            result = &mut queue => panic!("queue ended before graph mutation: {result:?}"),
            entered = timeout(BUDGET, entered.notified()) => entered.expect("graph mutation reply reached relay"),
        }
        let count = fixture
            .graph
            .query(
                "MATCH (m:Memory {memory_id: $memory}) RETURN count(m) AS count",
                Some([("memory".to_owned(), escape_string(LIVE))].into()),
            )
            .expect("read the real graph effect");
        assert_eq!(count[0]["count"], 1);
        let pool = fixture.pool.status();
        assert_eq!(pool.max_size, 2);
        let checked_out = pool.size - pool.available;

        let record = graph_request(&router, Method::GET, &uri);
        tokio::pin!(record);
        let early_response = timeout(Duration::from_secs(4), &mut record).await;
        release.notify_one();
        let settlement = async {
            timeout(BUDGET, &mut queue)
                .await
                .expect("queue settles after reply release")
                .expect("queue pass")
        };
        let (responded_while_held, (status, body), processed) = match early_response {
            Ok(response) => (true, response, settlement.await),
            Err(_) => {
                // Keep the existing pool waiter live while the queue settles.
                let (response, processed) = tokio::join!(record, settlement);
                (false, response, processed)
            }
        };
        assert_eq!(processed, 1);
        assert_eq!(status, StatusCode::OK, "native record response: {body}");
        assert_eq!(body["id"], OTHER);
        assert_eq!(body["project_id"], OTHER_PROJECT);
        assert_eq!(body["content"], cases["content"]);
        let db = fixture
            .pool
            .get()
            .await
            .expect("check settled queue record");
        let settled: bool = db
            .query_one(
                "SELECT graph_processed AND graph_status = 'completed' FROM memories
                 WHERE id = $1::text::uuid",
                &[&LIVE],
            )
            .await
            .expect("read queue settlement")
            .get(0);
        assert!(settled, "graph queue settled its pending record");
        assert!(
            responded_while_held,
            "native record waited for graph queue to release a checkout (held: {checked_out})"
        );
        assert_eq!(checked_out, 1, "graph queue must hold one checkout");
    };
    tokio::select! {
        result = held_graph_reply::relay(
            listener,
            upstream,
            held_graph_reply::ReplyFault::HoldMemoryMerge {
                entered: &entered,
                release: &release,
            },
        ) => {
            panic!("graph relay ended during the test: {result:?}");
        }
        () = exercise => {}
    }
}

#[tokio::test]
async fn failed_existing_relation_lookup_reports_partial_graph_rebuild() {
    let cases = cases();
    let mut fixture = Fixture::new(
        [cases["entities"].clone(), cases["relations"].clone()],
        None,
        None,
    )
    .await;
    fixture.seed(&cases, false).await;
    fixture
        .graph
        .query(
            "CREATE (a:_Entity {entity_key: $source, name: 'Mira', project_id: $project, is_global: false})
             CREATE (b:_Entity {entity_key: $destination, name: 'Ren', project_id: $project, is_global: false})
             CREATE (a)-[:FORMERLY_COLLABORATED]->(b)",
            Some(
                [
                    ("source".to_owned(), escape_string(&format!("p:36:{PROJECT}|n:4:mira"))),
                    ("destination".to_owned(), escape_string(&format!("p:36:{PROJECT}|n:3:ren"))),
                    ("project".to_owned(), escape_string(PROJECT)),
                ]
                .into(),
            ),
        )
        .expect("seed a candidate stale relationship");
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind private graph relay");
    let mut epoch = fixture.context.config_epoch();
    let config = Arc::make_mut(&mut epoch.active_values);
    let upstream = u16::try_from(config["databases.falkordb.port"].as_u64().unwrap()).unwrap();
    config.insert(
        "databases.falkordb.port".into(),
        json!(listener.local_addr().unwrap().port()),
    );
    epoch.revision += 1;
    assert!(
        fixture
            .context
            .config_publisher()
            .reload(|| async { Ok::<_, std::convert::Infallible>(epoch) })
            .await
            .expect("publish graph relay")
    );
    let rejected = AtomicBool::new(false);
    let uri = format!("{REBUILD}?project_id={PROJECT}");
    let (status, body) = tokio::select! {
        result = held_graph_reply::relay(
            listener,
            upstream,
            held_graph_reply::ReplyFault::RejectRelationRead(&rejected),
        ) => panic!("graph relay ended during the test: {result:?}"),
        response = timeout(BUDGET, request(&fixture, Method::POST, &uri)) => {
            response.expect("graph rebuild completes")
        }
    };
    assert!(
        rejected.load(Ordering::Relaxed),
        "existing-relation read reached relay"
    );
    assert_eq!(status, StatusCode::OK, "graph rebuild: {body}");
    assert_eq!(fixture.mentions(), 2, "remaining graph writes still apply");
    let previous = fixture
        .graph
        .query(
            "MATCH ()-[r:FORMERLY_COLLABORATED]->() RETURN count(r) AS count",
            None,
        )
        .expect("read the candidate stale relationship");
    assert_eq!(
        previous[0]["count"], 1,
        "failed read must not remove old edges"
    );
    assert_eq!(body["status_counts"]["partial_failure"], 1, "{body}");
    assert_eq!(body["memories_marked_processed"], 0, "{body}");
    let errors = body["failed_memories"][0]["errors"]
        .as_array()
        .expect("partial outcome errors");
    assert!(
        errors.iter().any(|error| {
            error
                .as_str()
                .is_some_and(|message| message.starts_with("relation_cleanup:"))
        }),
        "{body}"
    );
}

#[tokio::test]
async fn graph_clear_failure_preserves_memory_status() {
    let fixture = Fixture::new([], None, None).await;
    fixture.seed_memories(&cases()).await;
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind unavailable graph fixture");
    let port = listener.local_addr().expect("fixture graph address").port();
    let graph = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            drop(socket);
        }
    });
    let mut epoch = fixture.context.config_epoch();
    Arc::make_mut(&mut epoch.active_values)
        .insert("databases.falkordb.port".to_owned(), json!(port));
    fixture
        .context
        .config_publisher()
        .reload(|| async { Ok::<_, std::convert::Infallible>(epoch) })
        .await
        .expect("publish unavailable graph fixture settings");

    assert!(fixture.processed(LIVE).await);
    let (status, body) = request(
        &fixture,
        Method::POST,
        &format!("{CLEAR}?project_id={PROJECT}"),
    )
    .await;
    graph.abort();
    assert_eq!(
        status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "failed graph clear: {body}"
    );
    assert_eq!(body, json!({"detail": "Knowledge graph clear failed"}));
    let db = fixture
        .pool
        .get()
        .await
        .expect("fixture database connection");
    let row = db.query_one(
        "SELECT graph_processed, graph_status, graph_attempts FROM memories WHERE id = $1::text::uuid",
        &[&LIVE],
    ).await.expect("read unchanged graph status");
    assert_eq!(
        (
            row.get::<_, bool>(0),
            row.get::<_, String>(1).as_str(),
            row.get::<_, i32>(2)
        ),
        (true, "completed", 0)
    );
    assert!(fixture.processed(OTHER).await);
}

#[tokio::test]
async fn graph_reconcile_restores_missing_vector_index_with_current_markers() {
    let mut fixture = Fixture::new([], None, Some(VectorFixture::start().await)).await;
    fixture.seed_memories(&cases()).await;
    fixture
        .graph
        .query(
            "CREATE (:_Entity {entity_key: 'fixture-current', name: 'Synthetic entity',
                 embedding_dim: 3, embedding: vecf32([1.0, 0.0, 0.0])})",
            None,
        )
        .expect("seed a current vector without its index");
    let (status, body) = request(&fixture, Method::POST, RECONCILE).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "repair missing vector index: {body}"
    );
    let results = fixture
        .graph
        .query(
            "CALL db.idx.vector.queryNodes('_Entity', 'embedding', 1, vecf32([1.0, 0.0, 0.0]))
         YIELD node RETURN node.name AS name",
            None,
        )
        .expect("reconcile recreated the missing index for current vectors");
    assert_eq!(results[0]["name"], "Synthetic entity");
    assert_eq!(body["falkordb"]["entity_vectors_reembedded"], 0);
}

#[tokio::test]
async fn extraction_densify_and_reembed_match_python() {
    let cases = cases();
    let mut fixture = Fixture::new(
        [cases["entities"].clone(), cases["relations"].clone()],
        None,
        Some(VectorFixture::start().await),
    )
    .await;
    fixture.seed(&cases, false).await;
    for (id, project) in [
        (MATCHING_SYMBOL, PROJECT),
        (MATCHING_SYMBOL, OTHER_PROJECT),
        (BELOW_THRESHOLD, PROJECT),
    ] {
        fixture
            .graph
            .query(
                "CREATE (:CodeSymbol {id: $id, project: $project})",
                Some(
                    [
                        ("id".to_owned(), escape_string(id)),
                        ("project".to_owned(), escape_string(project)),
                    ]
                    .into_iter()
                    .collect(),
                ),
            )
            .expect("seed matching and excluded code symbols");
    }
    let (status, body) = request(
        &fixture,
        Method::POST,
        &format!("{REBUILD}?project_id={PROJECT}"),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "synthetic extraction rebuild: {body}"
    );
    assert_eq!(body["status_counts"]["success"], 1);
    assert_eq!(fixture.mentions(), 2);
    let relationships = fixture.graph.query(
        "MATCH (a:_Entity)-[r:COLLABORATES_WITH]->(b:_Entity) RETURN a.name AS source, b.name AS destination",
        None,
    ).expect("read typed extracted link");
    assert_eq!(relationships.len(), 1);
    assert_eq!(relationships[0]["source"], "Mira");
    assert_eq!(relationships[0]["destination"], "Ren");
    let links = fixture
        .graph
        .query(
            "MATCH (:_Entity)-[r:RELATES_TO_CODE]->(c:CodeSymbol)
         RETURN c.id AS id, c.project AS project, r.score AS score",
            None,
        )
        .expect("read scoped code links");
    assert_eq!(links.len(), 2);
    assert!(links.iter().all(|link| link["id"] == MATCHING_SYMBOL
        && link["project"] == PROJECT
        && link["score"] == 0.82));
    for _ in 0..2 {
        let result = maintenance_tool_fixture(
            &fixture.context,
            "densify_knowledge_graph_cooccurrence",
            &json!({"project_id": PROJECT, "weighted": false}),
        )
        .await
        .expect("graph densify tool");
        assert_eq!(result["success"], true);
        assert_eq!(result["result"]["pairs_total"], 1);
        assert_eq!(result["result"]["edges_after"], 1);
    }
    assert_eq!(
        fixture.mentions(),
        2,
        "repeated densify preserves mention edges"
    );
    let rows = fixture
        .graph
        .query(
            "MATCH (e:_Entity) RETURN e.name AS name, e.embedding_dim AS dim ORDER BY name",
            None,
        )
        .expect("read embedded entities");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["dim"], 3);
    assert_eq!(rows[1]["dim"], 3);
    fixture
        .graph
        .query(
            "MATCH (e:_Entity {name: 'Mira'}) SET e.embedding_dim = 2",
            None,
        )
        .expect("mark one vector stale");
    let (status, _) = request(&fixture, Method::POST, &format!("{RECONCILE}?dry_run=true")).await;
    assert_eq!(status, StatusCode::OK);
    let stale = fixture
        .graph
        .query(
            "MATCH (e:_Entity {embedding_dim: 2}) RETURN count(e) AS count",
            None,
        )
        .expect("dry-run leaves stale vector marker");
    assert_eq!(stale[0]["count"], 1);
    let (status, applied) = request(&fixture, Method::POST, RECONCILE).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(applied["falkordb"]["entity_vectors_reembedded"], 1);
    let repaired = fixture
        .graph
        .query(
            "MATCH (e:_Entity {embedding_dim: 3}) RETURN count(e) AS count",
            None,
        )
        .expect("applied reconcile repairs stale vector");
    assert_eq!(repaired[0]["count"], 2);
}

#[tokio::test]
async fn graph_densify_reads_stored_embedding_weights() {
    let mut fixture = Fixture::new([], None, None).await;
    fixture.seed_memories(&cases()).await;
    fixture
        .graph
        .query(
            "CREATE (m:Memory {memory_id: $memory, project_id: $project, is_global: false}),
                (a:_Entity {entity_key: 'fixture-a', project_id: $project, is_global: false,
                   embedding_dim: 3, embedding: vecf32([1.0, 0.0, 0.0])}),
                (b:_Entity {entity_key: 'fixture-b', project_id: $project, is_global: false,
                   embedding_dim: 3, embedding: vecf32([1.0, 0.0, 0.0])}),
                (a)-[:MENTIONED_IN]->(m), (b)-[:MENTIONED_IN]->(m)",
            Some(
                [
                    ("memory".to_owned(), json!(LIVE).to_string()),
                    ("project".to_owned(), json!(PROJECT).to_string()),
                ]
                .into_iter()
                .collect(),
            ),
        )
        .expect("seed weighted co-occurrence evidence");
    let weighted = maintenance_tool_fixture(
        &fixture.context,
        "densify_knowledge_graph_cooccurrence",
        &json!({"project_id": PROJECT, "weighted": true}),
    )
    .await
    .expect("weighted densify fixture");
    assert_eq!(weighted["result"]["pairs_merged"], 1);
    let weights = fixture.graph.query(
        "MATCH (:_Entity)-[r:CO_OCCURS]->(:_Entity) RETURN r.weight AS weight, r.support AS support",
        None,
    ).expect("read weighted co-occurrence");
    assert_eq!(weights[0]["support"], 1);
    assert!((weights[0]["weight"].as_f64().expect("co-occurrence weight") - 0.6).abs() < 1e-6);
}

const NON_ACTIONABLE_REPLY: &str = "I’m ready to extract named entities from content you provide.";
const MALFORMED_REPLY: &str = "{invalid synthetic model response";

async fn exhaustion_status<const N: usize>(
    replies: [Result<&str, TransportError>; N],
    expected_outcome: &str,
) -> (bool, String, i32) {
    let mut fixture = Fixture::new([], None, None).await;
    fixture.seed(&cases(), false).await;
    fixture
        .generator
        .replies
        .lock()
        .expect("generation replies")
        .extend(replies.map(|reply| reply.map(str::to_owned)));
    if N == 1 {
        let mut epoch = fixture.context.config_epoch();
        Arc::make_mut(&mut epoch.active_values).insert(
            "memory.kg.candidates".to_owned(),
            json!(["endpoint:fixture-json/fixture-first"]),
        );
        fixture
            .context
            .config_publisher()
            .reload(|| async { Ok::<_, std::convert::Infallible>(epoch) })
            .await
            .expect("publish a single generation candidate");
    }

    let (status, body) = request(
        &fixture,
        Method::POST,
        &format!("{REBUILD}?project_id={PROJECT}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "graph extraction report: {body}");
    {
        let calls = fixture.generator.requests.lock().expect("generation calls");
        assert_eq!(calls.len(), N);
        assert_eq!(calls[0]["model"], "fixture-first");
        if N == 2 {
            assert_eq!(calls[1]["model"], "fixture-next");
        }
    }

    assert_eq!(fixture.mentions(), 0);
    let db = fixture
        .pool
        .get()
        .await
        .expect("fixture database connection");
    let row = db
        .query_one(
            "SELECT graph_processed, graph_status, graph_attempts FROM memories WHERE id = $1::text::uuid",
            &[&LIVE],
        )
        .await
        .expect("read durable extraction outcome");
    assert_eq!(body["status_counts"][expected_outcome], 1, "{body}");
    assert!(!body.to_string().contains(MALFORMED_REPLY));
    (row.get(0), row.get(1), row.get(2))
}

#[tokio::test]
async fn graph_exhaustion_non_actionable_completes_without_attempt() {
    let row = exhaustion_status([Ok(NON_ACTIONABLE_REPLY)], "noop_no_entities").await;
    assert_eq!(row, (true, "completed".to_owned(), 0));
}

#[tokio::test]
async fn graph_exhaustion_malformed_consumes_attempt() {
    let row = exhaustion_status([Ok(MALFORMED_REPLY)], "deterministic_failure").await;
    assert_eq!(row, (false, "pending".to_owned(), 1));
}

#[tokio::test]
async fn graph_exhaustion_aggregate_consumes_attempt_even_when_last_is_non_actionable() {
    let row = exhaustion_status(
        [Ok(MALFORMED_REPLY), Ok(NON_ACTIONABLE_REPLY)],
        "deterministic_failure",
    )
    .await;
    assert_eq!(row, (false, "pending".to_owned(), 1));
}

#[tokio::test]
async fn graph_exhaustion_transport_keeps_pending_without_attempt() {
    let row = exhaustion_status(
        [Err(TransportError::Connect(
            "synthetic connect failure".into(),
        ))],
        "retryable_failure",
    )
    .await;
    assert_eq!(row, (false, "pending".to_owned(), 0));
}

#[tokio::test]
async fn prompt_overrides_match_and_refuse_before_effects() {
    let cases = cases();
    let fixture = Fixture::new([], None, None).await;
    fixture.seed(&cases, true).await;
    let (_, before) = request(&fixture, Method::GET, STATUS).await;
    let uri = format!("{REBUILD}?project_id={PROJECT}");
    let (status, body) = request(&fixture, Method::POST, &uri).await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid prompt override: {body}"
    );
    assert_eq!(
        body["detail"]["message"],
        "Unsupported prompt template syntax"
    );
    assert_eq!(body["detail"]["path"], "memory/extract_relations");
    assert!(
        fixture
            .generator
            .requests
            .lock()
            .expect("generation calls")
            .is_empty()
    );
    assert!(fixture.processed(LIVE).await);
    let (_, after) = request(&fixture, Method::GET, STATUS).await;
    assert_eq!(after, before);
    drop(fixture);

    let fixture = Fixture::new([cases["non_object"].clone()], None, None).await;
    fixture.seed(&cases, false).await;
    let (status, body) = request(&fixture, Method::POST, &uri).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "non-object extraction rebuild: {body}"
    );
    let failures = body["failed_memories"][0]["errors"].to_string();
    assert!(
        failures.contains(
            cases["non_object_type_error"]
                .as_str()
                .expect("synthetic TypeError")
        )
    );
    assert!(
        !body
            .to_string()
            .contains("synthetic reply body must stay private")
    );
    let calls = fixture.generator.requests.lock().expect("generation calls");
    assert_eq!(
        calls.len(),
        1,
        "a valid non-object outcome does not reach the fallback"
    );
    let messages = calls[0]["messages"].as_array().expect("endpoint messages");
    let prompt = messages
        .iter()
        .find(|message| message["role"] == "user")
        .expect("user prompt");
    assert_eq!(prompt["content"], cases["prompts"][0]["rendered"]);
}

#[tokio::test]
async fn prompt_scope_and_defaults_match_python() {
    let cases = cases();
    let fixture = Fixture::new([], None, None).await;
    fixture.seed_memories(&cases).await;
    let dream = &cases["dream_prompt"];
    let path = dream["path"].as_str().expect("synthetic dream path");
    let project = PROJECT.parse().expect("fixture project UUID");
    let variables = json!({"content": "notes"});
    let variables = variables.as_object().expect("prompt context");
    let specs = dream["variables"].to_string();
    let db = fixture
        .pool
        .get()
        .await
        .expect("fixture database connection");
    for (scope, owner) in [
        ("bundled", None),
        ("global", None),
        ("project", Some(project)),
    ] {
        let body = dream[scope].as_str().expect("synthetic dream record");
        db.execute(
            "INSERT INTO prompts (id, name, content, variables, scope, project_id)
             VALUES (gen_random_uuid(), $1, $2, $3::text::jsonb, $4, $5)",
            &[&path, &body, &specs, &scope, &owner],
        )
        .await
        .expect("seed scoped dream prompt");
        let rendered = render_prompt_fixture(&fixture.context, path, Some(project), variables)
            .await
            .expect("render scoped prompt");
        assert_eq!(json!(rendered), dream["rendered"][scope]);
    }
    let mut overrides = variables.clone();
    overrides.insert("prefix".to_owned(), json!("Override"));
    let rendered = render_prompt_fixture(&fixture.context, path, Some(project), &overrides)
        .await
        .expect("render runtime override");
    assert_eq!(json!(rendered), dream["rendered"]["override"]);
    assert_eq!(
        json!(
            render_prompt_fixture(&fixture.context, path, None, variables)
                .await
                .expect("render unscoped prompt")
        ),
        dream["rendered"]["global"]
    );
}
