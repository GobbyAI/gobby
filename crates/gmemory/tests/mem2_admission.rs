//! MEM-2 browser admission and public error carriers in isolated stores.

use std::{path::PathBuf, sync::Arc, time::Duration};

use axum::{
    Json, Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode},
    response::IntoResponse,
    routing::{get as route_get, post, put},
};
use gobby_core::{
    admission::{Admission, AgentClaims, Caller, Confinement},
    config::{EmbeddingConfig, FalkorConfig},
    embedding_generation::{
        CapturedEmbeddingConfig, EmbeddingGenerationSnapshot, EmbeddingGenerationState,
        EmbeddingServingSlot, serving_binding,
    },
    falkor::GraphClient,
    family::{
        ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, FramePublisher,
        PublishRefused, config_channel,
    },
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    route_family::RouteFamily,
    schema::{SchemaRunner, schema_identity},
};
use gobby_memory::{
    MemoryFamily,
    graph::{
        maintenance_fixture, maintenance_tool_fixture, project_reindex_tool_fixture,
        read_tool_fixture,
    },
};
use gobby_test_support::{
    database::{RunDatabase, start_migrated_run_database},
    falkor_store::isolated_falkor,
    hub_guard::{check_test_hub, database_url_for_tests},
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::mpsc,
    task::JoinHandle,
};
use tower::ServiceExt;

const PROJECT: &str = "00000000-0000-4000-8000-0000000000a1";
const FOREIGN_PROJECT: &str = "00000000-0000-4000-8000-0000000000b1";
const REBUILD: &str = "/api/memories/graph/rebuild";
const REBUILD_STATUS: &str = "/api/memories/graph/rebuild/status";
const OWN_MEMORY: &str = "00000000-0000-4000-8000-000000000001";
const GLOBAL_MEMORY: &str = "00000000-0000-4000-8000-000000000002";
const FOREIGN_MEMORY: &str = "00000000-0000-4000-8000-000000000003";
const GRAPH_SEED: &str = "CREATE
    (own:_Entity {entity_key: 'own', name: 'Own entity', project_id: '00000000-0000-4000-8000-0000000000a1', is_global: false, updated_at: 2}),
    (shared:_Entity {entity_key: 'shared', name: 'Global entity', is_global: true, updated_at: 1}),
    (foreign:_Entity {entity_key: 'foreign', name: 'Foreign entity', project_id: '00000000-0000-4000-8000-0000000000b1', is_global: false, updated_at: 3}),
    (own_memory:Memory {memory_id: '00000000-0000-4000-8000-000000000001', project_id: '00000000-0000-4000-8000-0000000000a1', is_global: false}),
    (shared_memory:Memory {memory_id: '00000000-0000-4000-8000-000000000002', is_global: true}),
    (foreign_memory:Memory {memory_id: '00000000-0000-4000-8000-000000000003', project_id: '00000000-0000-4000-8000-0000000000b1', is_global: false}),
    (own)-[:MENTIONED_IN]->(own_memory),
    (shared)-[:MENTIONED_IN]->(shared_memory),
    (foreign)-[:MENTIONED_IN]->(foreign_memory),
    (own)-[:RELATED_TO {updated_at: 1}]->(shared),
    (own)-[:RELATED_TO {updated_at: 2}]->(foreign)";

struct NoPublisher;

impl FramePublisher for NoPublisher {
    fn publish_frames(&self, _: &Value, _: Vec<String>) -> Result<(), PublishRefused> {
        Ok(())
    }
}

async fn database() -> RunDatabase {
    tokio::task::spawn_blocking(|| {
        let url = database_url_for_tests().expect("set isolated test hub URL");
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
        .expect("clone isolated admission database")
    })
    .await
    .expect("join admission database setup")
}

fn serving_pool(db: &RunDatabase) -> Arc<Pool> {
    Arc::new(
        Pool::build(
            db.url(),
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-memory-admission-test".into(),
                acquire_timeout: Duration::from_secs(2),
            },
        )
        .expect("build isolated admission pool"),
    )
}

fn context(db: &RunDatabase, settings: Value) -> FamilyContext {
    context_with(serving_pool(db), settings, 0, Extensions::new())
}

fn context_with(
    pool: Arc<Pool>,
    settings: Value,
    revision: i64,
    extensions: Extensions,
) -> FamilyContext {
    let (config_publisher, config) = config_channel(ConfigEpoch {
        revision,
        active_values: Arc::new(settings.as_object().expect("fixture settings").clone()),
    });
    FamilyContext::new(ContextParts {
        publisher: Arc::new(NoPublisher),
        backend: None,
        lease: None,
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

async fn graph_router(context: &FamilyContext) -> Router {
    let fixture = MemoryFamily::record_fixture();
    let family: &dyn RouteFamily<()> = &fixture;
    family
        .start(context)
        .await
        .expect("start isolated memory family");
    family.router()
}

struct GraphFixture {
    client: GraphClient,
    settings: Value,
}

impl GraphFixture {
    fn seed(db: &RunDatabase) -> Self {
        let isolated = isolated_falkor()
            .expect("verify isolated graph endpoint")
            .expect("configure isolated graph credential");
        let config = FalkorConfig {
            host: isolated.host,
            port: isolated.port,
            password: Some(isolated.password),
        };
        let name = format!(
            "mem2_admission_{}",
            db.name().expect("isolated database name")
        );
        let client = GraphClient::from_config(&config, &name).expect("open isolated graph fixture");
        let mut fixture = Self {
            client,
            settings: json!({
                "databases.falkordb.host": config.host,
                "databases.falkordb.port": config.port,
                "databases.falkordb.password": config.password,
                "databases.falkordb.graph_name": name,
            }),
        };
        fixture
            .client
            .query(GRAPH_SEED, None)
            .expect("seed isolated graph");
        fixture
    }
}

impl Drop for GraphFixture {
    fn drop(&mut self) {
        if self.client.delete_graph().is_err() {
            eprintln!("could not delete the isolated admission graph");
        }
    }
}

fn confined_browser() -> Admission {
    Admission::Admitted(Caller::BrowserConfined(Confinement {
        user_id: "fixture-user".into(),
        project_id: PROJECT.into(),
        session_id: None,
        run_id: None,
        expires_at: i64::MAX,
    }))
}

fn agent_caller() -> Admission {
    Admission::Admitted(Caller::Agent(AgentClaims {
        kind: "session".into(),
        session_id: "fixture-session".into(),
        project_id: PROJECT.into(),
        machine_id: "fixture-machine".into(),
        agent_run_id: None,
        managed_execution_id: None,
        iat: 0,
        exp: i64::MAX,
    }))
}

async fn get(router: &Router, path: &str, admission: Admission) -> (StatusCode, Value) {
    request(router, Method::GET, path, admission).await
}

async fn request(
    router: &Router,
    method: Method,
    path: &str,
    admission: Admission,
) -> (StatusCode, Value) {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .extension(admission)
                .body(Body::empty())
                .expect("build fixture request"),
        )
        .await
        .expect("dispatch memory request");
    let (parts, body) = response.into_parts();
    let bytes = to_bytes(body, 1024 * 1024)
        .await
        .expect("read fixture response");
    (
        parts.status,
        serde_json::from_slice(&bytes).expect("memory JSON response"),
    )
}

async fn retained_job(router: &Router, job_id: &str) -> Value {
    let path = format!("{REBUILD_STATUS}?job_id={job_id}");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (status, body) = get(router, &path, Admission::Admitted(Caller::BreakGlass)).await;
            assert_eq!(status, StatusCode::OK);
            if body["status"] != "running" {
                return body;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("rebuild reaches a retained state")
}

async fn seed_rebuild_prompts(context: &FamilyContext) {
    let connection = context
        .serve_pool()
        .expect("fixture pool")
        .get()
        .await
        .expect("fixture connection");
    connection.batch_execute(
        "INSERT INTO prompts (id, name, content, variables, scope) VALUES
         (gen_random_uuid(), 'memory/extract_entities', '{{ content }}', '{}', 'global'),
         (gen_random_uuid(), 'memory/extract_relations', '{{ content }} {{ entities }}', '{}', 'global'),
         (gen_random_uuid(), 'memory/delete_relations', '{{ existing_relations }} {{ new_relations }}', '{}', 'global');"
    ).await.expect("seed graph rebuild templates");
}

fn assert_relayed(path: &str) {
    let native: &dyn RouteFamily<()> = &gobby_memory::MEMORY;
    for admission in [confined_browser(), Admission::Admitted(Caller::BreakGlass)] {
        let (parts, _) = Request::builder()
            .uri(path)
            .extension(admission)
            .body(())
            .expect("build route claim probe")
            .into_parts();
        assert!(
            !native.claims(&parts),
            "native Memory must leave {path} on the relay"
        );
    }
}

mod confined_requests_cannot_touch_foreign_memory {
    use super::*;

    #[tokio::test]
    async fn confined_status_refuses_foreign_or_all_project_job() {
        assert_relayed(REBUILD_STATUS);
        let db = database().await;
        let graph = GraphFixture::seed(&db);
        let context = context(&db, graph.settings.clone());
        seed_rebuild_prompts(&context).await;
        let connection = context
            .serve_pool()
            .expect("fixture pool")
            .get()
            .await
            .expect("fixture connection");
        connection.batch_execute(&format!(
            "INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'Admitted'), ('{FOREIGN_PROJECT}', 'Foreign');"
        )).await.expect("seed both project selectors");
        let router = maintenance_fixture(&context);
        let (status, idle) = get(&router, REBUILD_STATUS, confined_browser()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(idle["status"], "idle");
        assert!(idle["job_id"].is_null());

        for (selector, allowed) in [
            (Some(PROJECT), true),
            (Some(FOREIGN_PROJECT), false),
            (None, false),
        ] {
            connection
                .batch_execute("BEGIN; LOCK TABLE memories IN ACCESS EXCLUSIVE MODE")
                .await
                .expect("hold the rebuild query while reading the active job");
            let mut start = format!("{REBUILD}?background=true");
            if let Some(project) = selector {
                start.push_str(&format!("&project_id={project}"));
            }
            let (status, started) = request(
                &router,
                Method::POST,
                &start,
                Admission::Admitted(Caller::BreakGlass),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "start rebuild: {started}");
            let id = started["job_id"].as_str().expect("started job ID");
            let explicit = format!("{REBUILD_STATUS}?job_id={id}");
            let active_without_id = get(&router, REBUILD_STATUS, confined_browser()).await;
            let active_with_id = get(&router, &explicit, confined_browser()).await;
            connection
                .batch_execute("ROLLBACK")
                .await
                .expect("release rebuild query");
            let retained = retained_job(&router, id).await;
            assert_eq!(retained["status"], "completed");
            let retained_without_id = get(&router, REBUILD_STATUS, confined_browser()).await;
            let retained_with_id = get(&router, &explicit, confined_browser()).await;
            if allowed {
                assert_eq!(active_without_id, active_with_id);
                assert_eq!(active_with_id.0, StatusCode::OK);
                assert_eq!(active_with_id.1["job_id"], id);
                assert_eq!(active_with_id.1["status"], "running");
                assert_eq!(retained_with_id, (StatusCode::OK, retained));
                assert_eq!(retained_without_id, retained_with_id);
            } else {
                for (status, body) in [
                    active_without_id,
                    active_with_id,
                    retained_without_id,
                    retained_with_id,
                ] {
                    assert_eq!(
                        status,
                        StatusCode::NOT_FOUND,
                        "selector {selector:?} returned a job snapshot"
                    );
                    assert!(body.get("project_id").is_none());
                    assert!(body.get("status_counts").is_none());
                }
            }
        }
    }

    pub(super) async fn seed_memories(context: &FamilyContext) {
        context.serve_pool().expect("fixture pool").get().await
            .expect("connect to isolated admission database")
            .batch_execute(
                "INSERT INTO projects (id, name) VALUES
                     ('00000000-0000-4000-8000-0000000000a1', 'Admitted'),
                     ('00000000-0000-4000-8000-0000000000b1', 'Foreign');
                 INSERT INTO memories (id, project_id, content, is_global, updated_at) VALUES
                     ('00000000-0000-4000-8000-000000000001', '00000000-0000-4000-8000-0000000000a1', 'Project memory', false, '2026-01-02 00:00:00Z'),
                     ('00000000-0000-4000-8000-000000000002', '00000000-0000-4000-8000-0000000000b1', 'Global memory', true, '2026-01-01 00:00:00Z'),
                     ('00000000-0000-4000-8000-000000000003', '00000000-0000-4000-8000-0000000000b1', 'Foreign memory', false, '2026-01-03 00:00:00Z');
                 INSERT INTO memory_crossrefs (source_id, target_id, similarity) VALUES
                     ('00000000-0000-4000-8000-000000000001', '00000000-0000-4000-8000-000000000002', 0.8),
                     ('00000000-0000-4000-8000-000000000001', '00000000-0000-4000-8000-000000000003', 0.9);",
            )
            .await
            .expect("seed local, global, and foreign graph endpoints");
    }

    #[tokio::test]
    async fn confined_graph_filters_project_and_global() {
        let db = database().await;
        let context = context(&db, json!({}));
        seed_memories(&context).await;
        let router = graph_router(&context).await;
        let path = "/api/memories/graph?memory_limit=2";
        let (status, unconfined) =
            get(&router, path, Admission::Admitted(Caller::BreakGlass)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(unconfined["memories"][0]["id"], FOREIGN_MEMORY);
        let (agent_status, agent) = get(&router, path, agent_caller()).await;
        assert_eq!(agent_status, StatusCode::OK);
        assert_eq!(
            agent, unconfined,
            "agent callers retain their existing scope"
        );

        let (status, confined) = get(&router, path, confined_browser()).await;
        assert_eq!(status, StatusCode::OK);
        let memories = confined["memories"].as_array().expect("visible memories");
        let ids: Vec<_> = memories
            .iter()
            .map(|row| row["id"].as_str().expect("memory ID"))
            .collect();
        assert_eq!(
            ids,
            [OWN_MEMORY, GLOBAL_MEMORY],
            "scope filters before the graph limit"
        );
        let edges = confined["crossrefs"].as_array().expect("visible edges");
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0]["source_id"], OWN_MEMORY);
        assert_eq!(edges[0]["target_id"], GLOBAL_MEMORY);
    }

    #[tokio::test]
    async fn confined_counts_filter_project_and_global() {
        let db = database().await;
        let graph = GraphFixture::seed(&db);
        let context = context(&db, graph.settings.clone());
        seed_memories(&context).await;
        let router = graph_router(&context).await;
        let path = "/api/memories/graph/counts";
        let (status, unconfined) =
            get(&router, path, Admission::Admitted(Caller::BreakGlass)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(unconfined["total_nodes"], 6);
        assert_eq!(unconfined["relationships"], 5);

        let (status, scoped) = get(&router, path, confined_browser()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            scoped["total_nodes"], 4,
            "exclude foreign graph nodes from counts"
        );
        assert_eq!(scoped["memory_nodes"], 2);
        assert_eq!(scoped["entity_nodes"], 2);
        assert_eq!(scoped["relationships"], 3);
        assert_eq!(scoped["entity_relationships"], 1);
        assert_eq!(scoped["mentioned_in_relationships"], 2);
    }

    #[tokio::test]
    async fn confined_entities_filter_project_and_global() {
        let db = database().await;
        let graph = GraphFixture::seed(&db);
        let context = context(&db, graph.settings.clone());
        seed_memories(&context).await;
        let router = graph_router(&context).await;
        let (status, scoped) = get(
            &router,
            "/api/memories/graph/entities?limit=2&relationship_limit=1",
            confined_browser(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let entities = scoped["entities"].as_array().expect("visible entities");
        let keys: Vec<_> = entities
            .iter()
            .map(|entity| entity["entity_key"].as_str().expect("entity key"))
            .collect();
        assert_eq!(
            keys,
            ["own", "shared"],
            "scope filters before the entity limit"
        );
        assert_eq!(entities[0]["memory_preview"], "Project memory");
        assert_eq!(entities[1]["memory_preview"], "Global memory");
        let relationships = scoped["relationships"]
            .as_array()
            .expect("visible relationships");
        assert_eq!(relationships.len(), 1);
        assert_eq!(relationships[0]["source_key"], "own");
        assert_eq!(relationships[0]["target_key"], "shared");
    }

    #[tokio::test]
    async fn confined_neighbors_match_python_without_exposing_other_projects() {
        assert_relayed("/api/memories/graph/entities/own/neighbors");
        let db = database().await;
        let graph = GraphFixture::seed(&db);
        let context = context(&db, graph.settings.clone());
        seed_memories(&context).await;
        let router = graph_router(&context).await;
        let (own_status, own) = get(
            &router,
            "/api/memories/graph/entities/own/neighbors",
            confined_browser(),
        )
        .await;
        assert_eq!(own_status, StatusCode::OK);
        let (missing_status, missing) = get(
            &router,
            "/api/memories/graph/entities/missing/neighbors",
            confined_browser(),
        )
        .await;
        let (foreign_status, foreign) = get(
            &router,
            "/api/memories/graph/entities/foreign/neighbors",
            confined_browser(),
        )
        .await;
        assert_eq!(
            foreign_status, missing_status,
            "foreign and absent centers must be indistinguishable"
        );
        assert_eq!(foreign, missing);
        assert_eq!(missing_status, StatusCode::OK, "{missing}");
        assert_eq!(missing, json!({"entities": [], "relationships": []}));
        let relationships = own["relationships"]
            .as_array()
            .expect("visible relationships");
        assert_eq!(relationships.len(), 1);
        assert_eq!(relationships[0]["source_key"], "own");
        assert_eq!(relationships[0]["target_key"], "shared");
    }
}

mod internal_errors_are_safe_and_waived {
    use super::*;
    use gobby_ai::{
        AiState,
        config::{AiConfigSnapshot, SecretSource},
        host::{AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError},
    };
    use gobby_core::route_family::BoxFut;
    use gobby_runtime::{config::ActiveState, secrets::SecretError};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::{Notify, watch};

    struct KeylessFixture;

    impl SecretSource for KeylessFixture {
        fn open_sealed<'a>(
            &'a self,
            _: &'a str,
            _: &'a [u8],
        ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
            panic!("fixture generation has no credentials")
        }

        fn secret<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
            Box::pin(async { Ok(None) })
        }
    }

    struct FailingGenerator {
        malformed: String,
        calls: AtomicUsize,
        hold_call: AtomicUsize,
        held: Notify,
        release: Notify,
    }

    impl AiHost for FailingGenerator {
        fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
            Box::pin(async move {
                let body = String::from_utf8_lossy(&request.body);
                assert!(
                    body.contains("Project memory") || body.contains("Global memory"),
                    "only fixture prompts reach generation"
                );
                let call = self.calls.fetch_add(1, Ordering::Relaxed) + 1;
                if call == self.hold_call.load(Ordering::Relaxed) {
                    self.held.notify_one();
                    self.release.notified().await;
                }
                Ok(HostResponse {
                    status: StatusCode::OK,
                    headers: axum::http::HeaderMap::new(),
                    body: json!({"choices": [{"message": {"content": self.malformed}}]})
                        .to_string()
                        .into(),
                })
            })
        }

        fn run(&self, _: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
            panic!("fixture generation never starts a subprocess")
        }

        fn which(&self, _: &str) -> Option<PathBuf> {
            None
        }

        fn jitter(&self, low: f64, _: f64) -> f64 {
            low
        }
    }

    fn generation_context(
        db: &RunDatabase,
        mut settings: Value,
        host: Arc<FailingGenerator>,
    ) -> FamilyContext {
        settings["memory.kg.max_rebuild_concurrency"] = json!(1);
        settings["memory.kg.candidates"] = json!(["endpoint:fixture-json/fixture-first"]);
        settings["ai.generation.endpoints.fixture-json.api_base"] = json!("http://127.0.0.1:9/v1");
        settings["ai.generation.endpoints.fixture-json.model"] = json!("fixture-first");
        settings["ai.generation.endpoints.fixture-json.protocol"] = json!("openai-compatible");
        let document = serde_json::from_value(json!({
            "active_values": settings, "active_bindings": {}, "desired_values": {},
            "desired_bindings": {}, "desired_overrides": {}, "pending_restart_keys": [], "failed_live_keys": {},
        })).expect("fixture generation settings");
        let snapshot = AiConfigSnapshot::from_active(
            ActiveState {
                revision: 0,
                document,
            },
            "memory-admission-fixture",
        )
        .expect("fixture endpoint binding");
        let (_, receiver) = watch::channel(Some(Arc::new(snapshot)));
        let mut extensions = Extensions::new();
        let state = AiState::new(receiver, Arc::new(KeylessFixture), host);
        extensions.insert_shared(Arc::new(gobby_ai::llm::TextGenerationService::new(
            Arc::clone(&state),
        )));
        extensions.insert(state);
        context_with(serving_pool(db), settings, 0, extensions)
    }

    const WAIVERS: &str = include_str!("fixtures/mem2/waivers.json");
    const FIXTURE_PASSWORD: &str = "mem2-test-only";
    const REINDEX: &str = "/api/memories/embeddings/reindex";
    const RECONCILE: &str = "/api/memories/reconcile";
    const INVALIDATE: &str = "/api/memories/invalidate";

    enum ReadSource {
        Memories,
        Projects,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum VectorOperation {
        Collection,
        Scroll,
        Delete,
        Upsert,
        Embed,
        None,
    }

    struct VectorFixture {
        base: String,
        faults: mpsc::UnboundedReceiver<VectorOperation>,
        server: JoinHandle<()>,
    }

    impl VectorFixture {
        async fn start(failure: VectorOperation, sentinel: &str) -> Self {
            let listener = TcpListener::bind(("127.0.0.1", 0))
                .await
                .expect("bind isolated vector fixture");
            let base = format!(
                "http://{}",
                listener.local_addr().expect("vector fixture address")
            );
            let (record, faults) = mpsc::unbounded_channel();
            let sentinel = sentinel.to_owned();
            let reply = move |operation: VectorOperation, result: Value| {
                if operation == failure {
                    let _ = record.send(operation);
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({"status": {"error": sentinel}})),
                    )
                        .into_response();
                }
                Json(result).into_response()
            };
            let collection = reply.clone();
            let scroll = reply.clone();
            let delete = reply.clone();
            let upsert = reply.clone();
            let app = Router::new()
                .route("/collections/{collection}", route_get(move || async move {
                    collection(VectorOperation::Collection, json!({"result": {"config": {"params": {"vectors": {"size": 3, "distance": "Cosine"}}}}}))
                }))
                .route("/collections/{collection}/points/scroll", post(move || async move {
                    scroll(VectorOperation::Scroll, json!({"result": {"points": [], "next_page_offset": null}}))
                }))
                .route("/collections/{collection}/points/delete", post(move || async move {
                    delete(VectorOperation::Delete, json!({"result": {"status": "completed"}}))
                }))
                .route("/collections/{collection}/points", put(move || async move {
                    upsert(VectorOperation::Upsert, json!({"result": {"status": "completed"}}))
                }))
                .route("/v1/embeddings", post(move || async move {
                    reply(VectorOperation::Embed, json!({"data": [{"index": 0, "embedding": [1.0, 0.0, 0.0]}]}))
                }));
            let server = tokio::spawn(async move {
                axum::serve(listener, app)
                    .await
                    .expect("serve isolated vector fixture")
            });
            Self {
                base,
                faults,
                server,
            }
        }

        async fn context(&self, db: &RunDatabase, mut settings: Value) -> FamilyContext {
            let pool = serving_pool(db);
            let snapshot = EmbeddingGenerationSnapshot::read(&pool)
                .await
                .expect("read fixture embedding state");
            let api_base = format!("{}/v1", self.base);
            settings["databases.qdrant.url"] = json!(self.base);
            settings["ai.embeddings.api_base"] = json!(api_base);
            settings["ai.embeddings.model"] = json!("fixture-embedding");
            settings["ai.embeddings.dim"] = json!(3);
            let binding = serving_binding(
                &snapshot,
                CapturedEmbeddingConfig {
                    config: EmbeddingConfig {
                        api_base,
                        model: "fixture-embedding".into(),
                        api_key: None,
                        query_prefix: None,
                        timeout_seconds: 5,
                    },
                    dim: 3,
                    revision: snapshot.revision,
                },
                0,
            )
            .expect("bind isolated embedding model");
            let lease = Arc::new(
                EmbeddingGenerationState::new(Arc::clone(&pool)).prepare_serving_lease(
                    PROJECT.parse().expect("fixture instance ID"),
                    &binding,
                    Duration::from_secs(40),
                    0,
                ),
            );
            lease
                .activate()
                .await
                .expect("activate fixture serving lease");
            let slot = Arc::new(EmbeddingServingSlot::default());
            let capture = slot
                .begin_retarget(&binding)
                .expect("capture fixture retarget");
            slot.publish_retarget(capture, binding, lease)
                .expect("publish fixture serving model");
            let mut extensions = Extensions::new();
            extensions.insert_shared(slot);
            context_with(pool, settings, snapshot.revision, extensions)
        }

        fn assert_injected(&mut self, operation: VectorOperation) {
            assert!(
                self.faults.try_recv().is_ok_and(|seen| seen == operation),
                "vector request reached the fault boundary"
            );
        }
    }

    impl Drop for VectorFixture {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    fn waiver(case_name: &str) -> Value {
        let fixtures: Value = serde_json::from_str(WAIVERS).expect("public error expectations");
        fixtures
            .get(case_name)
            .expect("named public error expectation")
            .clone()
    }

    async fn fixture_ddl(db: &RunDatabase, sql: String) {
        let url = db.url().to_owned();
        tokio::task::spawn_blocking(move || {
            connect_readwrite_without_grant(&url)
                .expect("connect as fixture schema owner")
                .batch_execute(&sql)
                .expect("install isolated fixture fault");
        })
        .await
        .expect("join fixture fault setup");
    }

    fn check_public_error(
        case_name: &str,
        case: &Value,
        status: u16,
        body: &Value,
    ) -> Result<(), String> {
        let sentinel = case["sentinel"].as_str().expect("injected error text");
        if body.to_string().contains(sentinel) {
            return Err(format!("internal error escaped in {case_name}"));
        }
        if let Some(expected) = case["status"].as_u64()
            && u64::from(status) != expected
        {
            return Err(format!(
                "{case_name} status: expected {expected}, got {status}"
            ));
        }
        let pointer = case["pointer"].as_str().expect("public error field");
        if body.pointer(pointer) != Some(&case["reason"]) {
            return Err(format!(
                "{case_name}: unexpected public reason at {pointer}: {:?}",
                body.pointer(pointer)
            ));
        }
        if let Some(counters) = case["counters"].as_object() {
            for (pointer, expected) in counters {
                if body.pointer(pointer) != Some(expected) {
                    return Err(format!(
                        "{case_name}: counter at {pointer} differs from {expected}"
                    ));
                }
            }
        }
        Ok(())
    }

    async fn fail_select(
        db: &RunDatabase,
        context: &FamilyContext,
        source: ReadSource,
        sentinel: &str,
    ) {
        confined_requests_cannot_touch_foreign_memory::seed_memories(context).await;
        let table = match source {
            ReadSource::Memories => "memories",
            ReadSource::Projects => "projects",
        };
        assert!(
            sentinel
                .bytes()
                .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
        );
        let setup = format!(
            "CREATE FUNCTION fixture_memory_select_error() RETURNS boolean LANGUAGE plpgsql AS $$
             BEGIN RAISE EXCEPTION '{sentinel}'; END; $$;
             ALTER TABLE {table} ENABLE ROW LEVEL SECURITY;
             CREATE POLICY fixture_memory_select ON {table} FOR SELECT USING (true);
             CREATE POLICY fixture_memory_select_error ON {table} AS RESTRICTIVE FOR SELECT
                 USING (fixture_memory_select_error());
             CREATE POLICY fixture_memory_update ON {table} FOR UPDATE USING (true);"
        );
        fixture_ddl(db, setup).await;
        let error = context
            .serve_pool()
            .expect("fixture pool")
            .get()
            .await
            .expect("serve connection")
            .query(&format!("SELECT id FROM {table}"), &[])
            .await
            .expect_err("runtime read must reach the injected error");
        assert_eq!(
            error.as_db_error().expect("database error").message(),
            sentinel
        );
    }

    struct FailingGraph {
        settings: Value,
        faults: mpsc::UnboundedReceiver<String>,
        server: JoinHandle<()>,
    }

    impl FailingGraph {
        async fn start(sentinel: String) -> Self {
            Self::matching(sentinel, None).await
        }

        async fn matching(sentinel: String, query_fragment: Option<&'static str>) -> Self {
            let listener = TcpListener::bind(("127.0.0.1", 0))
                .await
                .expect("bind graph error fixture");
            let port = listener.local_addr().expect("graph fixture address").port();
            let (record, faults) = mpsc::unbounded_channel();
            let server = tokio::spawn(async move {
                while let Ok((socket, _)) = listener.accept().await {
                    serve_graph_error(socket, &sentinel, query_fragment, &record).await;
                }
            });
            Self {
                settings: json!({
                    "databases.falkordb.host": "127.0.0.1",
                    "databases.falkordb.port": port,
                    "databases.falkordb.password": FIXTURE_PASSWORD,
                    "databases.falkordb.graph_name": "mem2_public_error_fixture",
                    "databases.falkordb.graph_search": true,
                }),
                faults,
                server,
            }
        }
    }

    impl Drop for FailingGraph {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    async fn serve_graph_error(
        socket: TcpStream,
        sentinel: &str,
        query_fragment: Option<&str>,
        record: &mpsc::UnboundedSender<String>,
    ) {
        let mut stream = BufReader::new(socket);
        let mut line = String::new();
        while stream
            .read_line(&mut line)
            .await
            .expect("read fixture command")
            != 0
        {
            let count: usize = line
                .trim_end()
                .strip_prefix('*')
                .expect("RESP array")
                .parse()
                .expect("RESP count");
            let mut arguments = Vec::with_capacity(count);
            for _ in 0..count {
                line.clear();
                stream
                    .read_line(&mut line)
                    .await
                    .expect("read fixture argument header");
                let length: usize = line
                    .trim_end()
                    .strip_prefix('$')
                    .expect("RESP bulk string")
                    .parse()
                    .expect("RESP bulk length");
                let mut argument = vec![0; length + 2];
                stream
                    .read_exact(&mut argument)
                    .await
                    .expect("read fixture argument");
                argument.truncate(length);
                arguments.push(String::from_utf8(argument).expect("text command"));
            }
            let command = arguments.first().expect("nonempty fixture command");
            let response = match command.as_str() {
                "AUTH" | "CLIENT" => "+OK\r\n".to_owned(),
                "PING" => "+PONG\r\n".to_owned(),
                "GRAPH.QUERY"
                    if query_fragment.is_some_and(|fragment| {
                        arguments
                            .get(2)
                            .is_none_or(|query| !query.contains(fragment))
                    }) =>
                {
                    "*3\r\n*0\r\n*0\r\n*0\r\n".to_owned()
                }
                "GRAPH.QUERY" | "GRAPH.DELETE" => {
                    record
                        .send(command.clone())
                        .expect("record injected graph error");
                    format!("-ERR {sentinel}\r\n")
                }
                other => panic!("unexpected graph fixture command {other}"),
            };
            stream
                .write_all(response.as_bytes())
                .await
                .expect("send fixture response");
            line.clear();
        }
    }

    async fn graph_error(
        case_name: &str,
        method: Method,
        path: &str,
        maintenance: bool,
    ) -> Result<(), String> {
        let case = waiver(case_name);
        let sentinel = case["sentinel"].as_str().expect("injected error text");
        let db = database().await;
        let mut graph = FailingGraph::start(sentinel.to_owned()).await;
        let context = context(&db, graph.settings.clone());
        let router = if maintenance {
            maintenance_fixture(&context)
        } else {
            graph_router(&context).await
        };
        let (status, body) = request(
            &router,
            method,
            path,
            Admission::Admitted(Caller::BreakGlass),
        )
        .await;
        assert!(
            graph.faults.try_recv().is_ok(),
            "the graph fixture must inject the failure"
        );
        check_public_error(case_name, &case, status.as_u16(), &body)
    }

    async fn memory_read_error(
        case_name: &str,
        method: Method,
        path: &str,
        maintenance: bool,
    ) -> Result<(), String> {
        let case = waiver(case_name);
        let db = database().await;
        let context = context(&db, json!({}));
        fail_select(
            &db,
            &context,
            ReadSource::Memories,
            case["sentinel"].as_str().expect("injected error text"),
        )
        .await;
        let router = if maintenance {
            maintenance_fixture(&context)
        } else {
            graph_router(&context).await
        };
        let (status, body) = request(
            &router,
            method,
            path,
            Admission::Admitted(Caller::BreakGlass),
        )
        .await;
        check_public_error(case_name, &case, status.as_u16(), &body)
    }

    async fn project_read_error(case_name: &str, path: &str) -> Result<(), String> {
        let case = waiver(case_name);
        let db = database().await;
        let context = context(&db, json!({}));
        fail_select(
            &db,
            &context,
            ReadSource::Projects,
            case["sentinel"].as_str().expect("injected error text"),
        )
        .await;
        let router = maintenance_fixture(&context);
        let (status, body) = request(
            &router,
            Method::POST,
            &format!("{path}?project_id={PROJECT}"),
            Admission::Admitted(Caller::BreakGlass),
        )
        .await;
        check_public_error(case_name, &case, status.as_u16(), &body)
    }

    #[tokio::test]
    async fn entity_graph_returns_fixed_error_when_backing_lookup_fails() {
        const SENTINEL: &str = "MEM2_GRAPH_BACKING_READ_FAILED";
        let db = database().await;
        let graph = GraphFixture::seed(&db);
        let context = context(&db, graph.settings.clone());
        fail_select(&db, &context, ReadSource::Memories, SENTINEL).await;
        let router = graph_router(&context).await;
        let path = format!(
            "/api/memories/graph/entities?project_id={PROJECT}&limit=2&relationship_limit=1"
        );

        let (status, payload) = get(&router, &path, confined_browser()).await;

        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{payload}");
        assert_eq!(payload, json!({"detail": "Entity graph lookup failed"}));
    }

    #[tokio::test]
    async fn s4_http_graph() {
        assert_eq!(
            memory_read_error("http_graph", Method::GET, "/api/memories/graph", false).await,
            Ok(())
        );
    }

    #[tokio::test]
    async fn s4_http_crossrefs() {
        assert_eq!(
            memory_read_error(
                "http_crossrefs",
                Method::POST,
                "/api/memories/crossrefs/rebuild",
                true,
            )
            .await,
            Ok(())
        );
    }

    #[tokio::test]
    async fn s4_http_reconcile() {
        assert_eq!(
            memory_read_error(
                "http_reconcile",
                Method::POST,
                "/api/memories/reconcile",
                true,
            )
            .await,
            Ok(())
        );
    }

    #[tokio::test]
    async fn s4_http_reindex() {
        assert_eq!(
            project_read_error("http_reindex", "/api/memories/embeddings/reindex").await,
            Ok(())
        );
    }

    #[tokio::test]
    async fn s4_http_invalidate() {
        assert_eq!(
            project_read_error("http_invalidate", "/api/memories/invalidate").await,
            Ok(())
        );
    }

    #[tokio::test]
    async fn s4_mcp_crossrefs() {
        let case_name = "mcp_crossrefs";
        let case = waiver(case_name);
        let db = database().await;
        let context = context(&db, json!({}));
        fail_select(
            &db,
            &context,
            ReadSource::Memories,
            case["sentinel"].as_str().expect("injected error text"),
        )
        .await;
        let body = maintenance_tool_fixture(&context, "rebuild_crossrefs", &json!({}))
            .await
            .expect("crossrefs tool result");
        assert_eq!(check_public_error(case_name, &case, 200, &body), Ok(()));
    }

    #[tokio::test]
    async fn s4_mcp_related() {
        let case_name = "mcp_related";
        let case = waiver(case_name);
        let db = database().await;
        let context = context(&db, json!({}));
        fail_select(
            &db,
            &context,
            ReadSource::Memories,
            case["sentinel"].as_str().expect("injected error text"),
        )
        .await;
        let body = read_tool_fixture(
            &context,
            PROJECT,
            "get_related_memories",
            &json!({"memory_id": OWN_MEMORY}),
        )
        .await
        .expect("related tool result");
        assert_eq!(check_public_error(case_name, &case, 200, &body), Ok(()));
    }

    #[tokio::test]
    async fn s4_mcp_graph_search() {
        let case_name = "mcp_graph_search";
        let case = waiver(case_name);
        let db = database().await;
        let mut graph = FailingGraph::start(
            case["sentinel"]
                .as_str()
                .expect("injected error text")
                .to_owned(),
        )
        .await;
        let context = context(&db, graph.settings.clone());
        let body = read_tool_fixture(
            &context,
            PROJECT,
            "search_knowledge_graph",
            &json!({"query": "fixture"}),
        )
        .await
        .expect("graph search tool result");
        assert!(
            graph.faults.try_recv().is_ok(),
            "graph search reaches the injected error"
        );
        assert_eq!(check_public_error(case_name, &case, 200, &body), Ok(()));
    }

    #[tokio::test]
    async fn s4_http_counts() {
        assert_eq!(
            graph_error(
                "http_counts",
                Method::GET,
                "/api/memories/graph/counts",
                false,
            )
            .await,
            Ok(())
        );
    }

    #[tokio::test]
    async fn s4_http_entities() {
        assert_eq!(
            graph_error(
                "http_entities",
                Method::GET,
                "/api/memories/graph/entities",
                false,
            )
            .await,
            Ok(())
        );
    }

    #[tokio::test]
    async fn s4_http_neighbors() {
        assert_eq!(
            graph_error(
                "http_neighbors",
                Method::GET,
                "/api/memories/graph/entities/own/neighbors",
                false,
            )
            .await,
            Ok(())
        );
    }

    #[tokio::test]
    async fn s4_http_graph_clear() {
        assert_eq!(
            graph_error(
                "http_graph_clear",
                Method::POST,
                "/api/memories/graph/clear",
                true,
            )
            .await,
            Ok(())
        );
    }

    #[tokio::test]
    async fn s4_falkor_report() {
        assert_eq!(
            graph_error(
                "falkor_report",
                Method::POST,
                "/api/memories/reconcile?dry_run=true",
                true,
            )
            .await,
            Ok(())
        );
    }

    async fn failed_graph_rebuild(case_name: &str, background: bool) -> Result<(), String> {
        let case = waiver(case_name);
        let db = database().await;
        let graph =
            FailingGraph::start(case["sentinel"].as_str().expect("sentinel").to_owned()).await;
        let context = context(&db, graph.settings.clone());
        seed_rebuild_prompts(&context).await;
        fail_select(
            &db,
            &context,
            ReadSource::Memories,
            case["sentinel"].as_str().expect("sentinel"),
        )
        .await;
        let router = maintenance_fixture(&context);
        let path = format!("{REBUILD}?background={background}");
        let (status, body) = request(
            &router,
            Method::POST,
            &path,
            Admission::Admitted(Caller::BreakGlass),
        )
        .await;
        if background {
            assert_eq!(
                status,
                StatusCode::ACCEPTED,
                "start failing rebuild: {body}"
            );
            let id = body["job_id"].as_str().expect("started job ID");
            let retained = retained_job(&router, id).await;
            assert_eq!(retained["job_id"], id);
            check_public_error(case_name, &case, 200, &retained)
        } else {
            check_public_error(case_name, &case, status.as_u16(), &body)
        }
    }

    #[tokio::test]
    async fn s4_http_graph_rebuild() {
        assert_eq!(
            failed_graph_rebuild("http_graph_rebuild", false).await,
            Ok(())
        );
    }

    #[tokio::test]
    async fn s4_http_job_error() {
        assert_eq!(failed_graph_rebuild("http_job_error", true).await, Ok(()));
    }

    async fn mcp_graph_error(case_name: &str, tool: &str) -> Result<(), String> {
        let case = waiver(case_name);
        let db = database().await;
        let mut graph =
            FailingGraph::start(case["sentinel"].as_str().expect("sentinel").to_owned()).await;
        let context = context(&db, graph.settings.clone());
        let body = maintenance_tool_fixture(&context, tool, &json!({}))
            .await
            .expect("graph tool result");
        assert!(
            graph.faults.try_recv().is_ok(),
            "the graph fixture must inject the failure"
        );
        check_public_error(case_name, &case, 200, &body)
    }

    #[tokio::test]
    async fn s4_mcp_recluster() {
        assert_eq!(
            mcp_graph_error("mcp_recluster", "recluster_knowledge_graph_entities").await,
            Ok(())
        );
    }

    #[tokio::test]
    async fn s4_mcp_densify() {
        assert_eq!(
            mcp_graph_error("mcp_densify", "densify_knowledge_graph_cooccurrence").await,
            Ok(())
        );
    }

    #[tokio::test]
    async fn s4_invalidate_crossrefs() {
        let case_name = "invalidate_crossrefs";
        let case = waiver(case_name);
        let db = database().await;
        let context = context(&db, json!({}));
        fail_select(
            &db,
            &context,
            ReadSource::Memories,
            case["sentinel"].as_str().expect("sentinel"),
        )
        .await;
        let router = maintenance_fixture(&context);
        let path = format!("/api/memories/invalidate?project_id={PROJECT}");
        let (status, body) = request(
            &router,
            Method::POST,
            &path,
            Admission::Admitted(Caller::BreakGlass),
        )
        .await;
        assert_eq!(
            check_public_error(case_name, &case, status.as_u16(), &body),
            Ok(())
        );
    }

    async fn vector_http_error(
        case_name: &str,
        operation: VectorOperation,
        path: &str,
    ) -> Result<(), String> {
        let case = waiver(case_name);
        let db = database().await;
        let mut vectors =
            VectorFixture::start(operation, case["sentinel"].as_str().expect("sentinel")).await;
        let context = vectors.context(&db, json!({})).await;
        confined_requests_cannot_touch_foreign_memory::seed_memories(&context).await;
        let router = maintenance_fixture(&context);
        let (status, body) = request(
            &router,
            Method::POST,
            path,
            Admission::Admitted(Caller::BreakGlass),
        )
        .await;
        vectors.assert_injected(operation);
        check_public_error(case_name, &case, status.as_u16(), &body)
    }

    #[tokio::test]
    async fn s4_qdrant_report() {
        assert_eq!(
            vector_http_error(
                "qdrant_report",
                VectorOperation::Scroll,
                &format!("{RECONCILE}?dry_run=true"),
            )
            .await,
            Ok(())
        );
    }

    #[tokio::test]
    async fn s4_invalidate_vectors() {
        assert_eq!(
            vector_http_error("invalidate_vectors", VectorOperation::Delete, INVALIDATE).await,
            Ok(())
        );
    }

    #[tokio::test]
    async fn s4_http_reindex_project_result() {
        assert_eq!(
            vector_http_error(
                "http_reindex_project_result",
                VectorOperation::Collection,
                &format!("{REINDEX}?project_id={PROJECT}"),
            )
            .await,
            Ok(())
        );
    }

    #[tokio::test]
    async fn s4_http_reindex_global_result() {
        assert_eq!(
            vector_http_error(
                "http_reindex_global_result",
                VectorOperation::Collection,
                REINDEX,
            )
            .await,
            Ok(())
        );
    }

    #[tokio::test]
    async fn s4_reindex_failure_upsert() {
        assert_eq!(
            vector_http_error("reindex_failure_upsert", VectorOperation::Upsert, RECONCILE).await,
            Ok(())
        );
    }

    #[tokio::test]
    async fn s4_reindex_failure_item() {
        assert_eq!(
            vector_http_error("reindex_failure_item", VectorOperation::Embed, RECONCILE).await,
            Ok(())
        );
    }

    #[tokio::test]
    async fn s4_reindex_failure_load() {
        let case_name = "reindex_failure_load";
        let case = waiver(case_name);
        let sentinel = case["sentinel"].as_str().expect("sentinel");
        let db = database().await;
        let vectors = VectorFixture::start(VectorOperation::None, "").await;
        let context = vectors.context(&db, json!({})).await;
        confined_requests_cannot_touch_foreign_memory::seed_memories(&context).await;
        fixture_ddl(&db, format!(
            "CREATE FUNCTION fixture_memory_load_error() RETURNS boolean LANGUAGE plpgsql AS $$
             BEGIN
                 IF position('FOR SHARE' IN current_query()) > 0 THEN RAISE EXCEPTION '{sentinel}'; END IF;
                 RETURN true;
             END; $$;
             ALTER TABLE memories ENABLE ROW LEVEL SECURITY;
             CREATE POLICY fixture_memory_load_error ON memories FOR SELECT USING (fixture_memory_load_error());
             CREATE POLICY fixture_memory_update ON memories FOR UPDATE USING (true);"
        )).await;
        let error = context
            .serve_pool()
            .expect("fixture pool")
            .get()
            .await
            .expect("fixture connection")
            .query("SELECT id FROM memories FOR SHARE", &[])
            .await
            .expect_err("locked row load reaches fixture error");
        assert_eq!(
            error.as_db_error().expect("database error").message(),
            sentinel
        );
        let router = maintenance_fixture(&context);
        let (status, body) = request(
            &router,
            Method::POST,
            RECONCILE,
            Admission::Admitted(Caller::BreakGlass),
        )
        .await;
        assert_eq!(
            check_public_error(case_name, &case, status.as_u16(), &body),
            Ok(())
        );
    }

    #[tokio::test]
    async fn s4_entity_reembed_report() {
        let case_name = "entity_reembed_report";
        let case = waiver(case_name);
        let db = database().await;
        let mut graph = FailingGraph::matching(
            case["sentinel"].as_str().expect("sentinel").to_owned(),
            Some("e.embedding_dim"),
        )
        .await;
        let vectors = VectorFixture::start(VectorOperation::None, "").await;
        let context = vectors.context(&db, graph.settings.clone()).await;
        let router = maintenance_fixture(&context);
        let (status, body) = request(
            &router,
            Method::POST,
            RECONCILE,
            Admission::Admitted(Caller::BreakGlass),
        )
        .await;
        assert!(
            graph.faults.try_recv().is_ok(),
            "entity re-embed query reached the fault boundary: {body}"
        );
        assert_eq!(
            check_public_error(case_name, &case, status.as_u16(), &body),
            Ok(())
        );
    }

    async fn mcp_reindex_result_error(case_name: &str, project: bool) -> Result<(), String> {
        let case = waiver(case_name);
        let db = database().await;
        let mut vectors = VectorFixture::start(
            VectorOperation::Collection,
            case["sentinel"].as_str().expect("sentinel"),
        )
        .await;
        let context = vectors.context(&db, json!({})).await;
        confined_requests_cannot_touch_foreign_memory::seed_memories(&context).await;
        let body = if project {
            project_reindex_tool_fixture(&context, PROJECT.parse().expect("project ID")).await
        } else {
            maintenance_tool_fixture(&context, "reindex_embeddings", &json!({})).await
        }
        .expect("reindex tool result");
        vectors.assert_injected(VectorOperation::Collection);
        check_public_error(case_name, &case, 200, &body)
    }

    #[tokio::test]
    async fn s4_mcp_reindex_project_result() {
        assert_eq!(
            mcp_reindex_result_error("mcp_reindex_project_result", true).await,
            Ok(())
        );
    }

    #[tokio::test]
    async fn s4_mcp_reindex_global_result() {
        assert_eq!(
            mcp_reindex_result_error("mcp_reindex_global_result", false).await,
            Ok(())
        );
    }

    #[tokio::test]
    async fn s4_mcp_reindex() {
        let case_name = "mcp_reindex";
        let case = waiver(case_name);
        let db = database().await;
        let vectors = VectorFixture::start(VectorOperation::None, "").await;
        let context = vectors.context(&db, json!({})).await;
        fail_select(
            &db,
            &context,
            ReadSource::Memories,
            case["sentinel"].as_str().expect("sentinel"),
        )
        .await;
        let body = maintenance_tool_fixture(&context, "reindex_embeddings", &json!({}))
            .await
            .expect("reindex tool result");
        assert_eq!(check_public_error(case_name, &case, 200, &body), Ok(()));
    }

    #[tokio::test]
    async fn s4_mcp_graph_rebuild() {
        let case_name = "mcp_graph_rebuild";
        let case = waiver(case_name);
        let db = database().await;
        let graph =
            FailingGraph::start(case["sentinel"].as_str().expect("sentinel").to_owned()).await;
        let context = context(&db, graph.settings.clone());
        seed_rebuild_prompts(&context).await;
        fail_select(
            &db,
            &context,
            ReadSource::Memories,
            case["sentinel"].as_str().expect("sentinel"),
        )
        .await;
        let body = maintenance_tool_fixture(&context, "rebuild_knowledge_graph", &json!({}))
            .await
            .expect("rebuild tool result");
        assert_eq!(check_public_error(case_name, &case, 200, &body), Ok(()));
    }

    async fn failed_memory_carriers(case_name: &str, fail_state: bool) -> Option<u64> {
        let case = waiver(case_name);
        let sentinel = case["sentinel"].as_str().expect("sentinel");
        let db = database().await;
        let graph = FailingGraph::start("UNEXPECTED_GRAPH_REQUEST".to_owned()).await;
        let generator = Arc::new(FailingGenerator {
            malformed: if fail_state {
                "{synthetic malformed content".to_owned()
            } else {
                format!("{{{sentinel}")
            },
            calls: AtomicUsize::new(0),
            hold_call: AtomicUsize::new(0),
            held: Notify::new(),
            release: Notify::new(),
        });
        let context = generation_context(&db, graph.settings.clone(), Arc::clone(&generator));
        seed_rebuild_prompts(&context).await;
        confined_requests_cannot_touch_foreign_memory::seed_memories(&context).await;
        // Keep two owned inputs so the coalesced response can observe the first failure.
        context
            .serve_pool()
            .expect("fixture pool")
            .get()
            .await
            .expect("fixture connection")
            .execute(
                "UPDATE memories SET project_id = $1::text::uuid WHERE id = $2::text::uuid",
                &[&PROJECT, &GLOBAL_MEMORY],
            )
            .await
            .expect("give the fixture project a second owned memory");
        if fail_state {
            fixture_ddl(&db, format!(
                "CREATE FUNCTION fixture_graph_retry_error() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN
                     IF NEW.graph_attempts > OLD.graph_attempts THEN RAISE EXCEPTION '{sentinel}'; END IF;
                     RETURN NEW;
                 END; $$;
                 CREATE TRIGGER fixture_graph_retry_error BEFORE UPDATE ON memories FOR EACH ROW EXECUTE FUNCTION fixture_graph_retry_error();"
            )).await;
            let error = context
                .serve_pool()
                .expect("fixture pool")
                .get()
                .await
                .expect("fixture connection")
                .execute(
                    "UPDATE memories SET graph_attempts = graph_attempts + 1",
                    &[],
                )
                .await
                .expect_err("retry state reaches fixture error");
            assert_eq!(
                error.as_db_error().expect("database error").message(),
                sentinel
            );
        }

        let router = maintenance_fixture(&context);
        let admitted = Admission::Admitted(Caller::BreakGlass);
        let path = format!("{REBUILD}?project_id={PROJECT}");
        let (status, immediate) = request(&router, Method::POST, &path, admitted.clone()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(generator.calls.load(Ordering::Relaxed), 2);
        generator.hold_call.store(4, Ordering::Relaxed);
        let path = format!("{path}&background=true");
        let (status, started) = request(&router, Method::POST, &path, admitted.clone()).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let id = started["job_id"].as_str().expect("started job ID");
        tokio::time::timeout(Duration::from_secs(5), generator.held.notified())
            .await
            .expect("hold the second memory after the first failure");
        let (status, coalesced) = request(&router, Method::POST, &path, admitted).await;
        generator.release.notify_one();
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(coalesced["job_id"], id);
        assert_eq!(coalesced["already_running"], true);
        let retained = retained_job(&router, id).await;
        assert_eq!(retained["status"], "completed");

        for (envelope, errors, body) in [
            (&immediate, 2, &immediate),
            (&coalesced, 1, &coalesced),
            (&retained, 2, &retained),
            (&retained, 2, &retained["result"]),
        ] {
            assert!(
                !envelope.to_string().contains(sentinel),
                "private rebuild failure escaped in {case_name}"
            );
            assert_eq!(body["errors"], errors);
            assert_eq!(body["memories_marked_processed"], 0);
            let failures = body["failed_memories"]
                .as_array()
                .expect("failed rebuild memories");
            assert_eq!(failures.len(), errors as usize);
            for failure in failures {
                assert!(
                    failure["memory_id"] == OWN_MEMORY || failure["memory_id"] == GLOBAL_MEMORY
                );
                assert_eq!(
                    failure.pointer(case["pointer"].as_str().expect("nested error pointer")),
                    Some(&case["reason"])
                );
            }
        }
        retained["errors"].as_u64()
    }

    #[tokio::test]
    async fn s4_failed_memory_errors() {
        assert_eq!(
            failed_memory_carriers("failed_memory_errors", false).await,
            Some(2)
        );
    }

    #[tokio::test]
    async fn s4_failed_memory_state() {
        assert_eq!(
            failed_memory_carriers("failed_memory_state", true).await,
            Some(2)
        );
    }
}
