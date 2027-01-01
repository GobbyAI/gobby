//! MEM-2 browser admission and public error carriers in isolated stores.

use std::{path::PathBuf, sync::Arc, time::Duration};

use axum::{
    Json, Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode},
    response::{IntoResponse, Response},
    routing::{get as route_get, post, put},
};
use gobby_core::{
    admission::{
        ADMISSION_UNAVAILABLE, Admission, AgentClaims, Caller, Confinement, ObjectScope, Refusal,
    },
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
    write_fence::WriteFence,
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
const INVALIDATE: &str = "/api/memories/invalidate";
const REBUILD: &str = "/api/memories/graph/rebuild";
const REBUILD_STATUS: &str = "/api/memories/graph/rebuild/status";
const OWN_MEMORY: &str = "00000000-0000-4000-8000-000000000001";
const GLOBAL_MEMORY: &str = "00000000-0000-4000-8000-000000000002";
const FOREIGN_MEMORY: &str = "00000000-0000-4000-8000-000000000003";
const DEPLOYMENT: &str = "
    INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
    VALUES ('admission-fixture', 1, 'fixture');";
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
        .expect("clone isolated admission database");
        connect_readwrite_without_grant(database.url())
            .expect("connect to the isolated database")
            .batch_execute(DEPLOYMENT)
            .expect("seed the current deployment");
        database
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
        .expect("build isolated admission pool")
        .with_fence(WriteFence::new("admission-fixture", 1)),
    )
}

fn context(db: &RunDatabase, settings: Value) -> FamilyContext {
    context_with(serving_pool(db), settings, 0, Extensions::new())
}

fn context_with(
    pool: Arc<Pool>,
    settings: Value,
    revision: i64,
    mut extensions: Extensions,
) -> FamilyContext {
    extensions.insert(gobby_memory::graph::MaintenanceCoordination::default());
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
        let isolated = isolated_falkor().expect("verify isolated graph endpoint");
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
    send(router, method, path, Some(admission)).await
}

/// One request, with the admission attached as the front door would, or with none.
async fn send(
    router: &Router,
    method: Method,
    path: &str,
    admission: Option<Admission>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(admission) = admission {
        builder = builder.extension(admission);
    }
    let response = router
        .clone()
        .oneshot(builder.body(Body::empty()).expect("build fixture request"))
        .await
        .expect("dispatch memory request");
    answer(response).await
}

async fn answer(response: Response) -> (StatusCode, Value) {
    let (parts, body) = response.into_parts();
    let bytes = to_bytes(body, 1024 * 1024)
        .await
        .expect("read fixture response");
    (
        parts.status,
        serde_json::from_slice(&bytes).expect("memory JSON response"),
    )
}

#[test]
fn native_serve_claims_only_post_for_invalidate() {
    let native = MemoryFamily::serve_records(true);
    let proxy = MemoryFamily::serve_records(false);
    let native: &dyn RouteFamily<()> = &native;
    let proxy: &dyn RouteFamily<()> = &proxy;
    let (get, _) = Request::get(INVALIDATE).body(()).unwrap().into_parts();
    let (post, _) = Request::post(INVALIDATE).body(()).unwrap().into_parts();

    assert!(!native.claims(&get));
    assert!(!proxy.claims(&post));
    assert!(
        native.claims(&post),
        "Native serve must own POST invalidate before readiness"
    );
}

#[tokio::test]
async fn backfill_routes_only_to_native_operator_maintenance() {
    let path = "/api/memories/backfill-unscoped-lessons";
    let native = MemoryFamily::serve_records(true);
    let proxy = MemoryFamily::serve_records(false);
    let native: &dyn RouteFamily<()> = &native;
    let proxy: &dyn RouteFamily<()> = &proxy;
    for method in [Method::POST, Method::GET, Method::PUT, Method::DELETE] {
        let (parts, _) = Request::builder()
            .method(method.clone())
            .uri(path)
            .body(())
            .unwrap()
            .into_parts();
        assert!(!proxy.claims(&parts));
        assert_eq!(native.claims(&parts), method == Method::POST, "{method}");
    }

    let router = native.router();
    let malformed = format!("{path}?project_id=not-a-uuid");
    for (caller, status, code) in [
        (None, StatusCode::UNAUTHORIZED, "missing_auth"),
        (
            Some(agent_caller()),
            StatusCode::UNAUTHORIZED,
            "route_not_permitted",
        ),
        (
            Some(confined_browser()),
            StatusCode::FORBIDDEN,
            "browser_authority_refused",
        ),
        (
            Some(Admission::Admitted(Caller::BreakGlass)),
            StatusCode::SERVICE_UNAVAILABLE,
            "memory_unavailable",
        ),
    ] {
        let (actual, body) = send(&router, Method::POST, &malformed, caller).await;
        assert_eq!(actual, status, "{code}: {body}");
        assert_eq!(body["code"], code);
    }
}

#[tokio::test]
async fn native_serve_invalidate_checks_operator_before_readiness() {
    let family = MemoryFamily::serve_records(true);
    let family: &dyn RouteFamily<()> = &family;
    let router = family.router();
    let path = format!("{INVALIDATE}?project_id={PROJECT}&project_id={FOREIGN_PROJECT}");
    for (label, caller, expected_status, expected_code) in [
        (
            "anonymous",
            Admission::Unauthenticated,
            StatusCode::UNAUTHORIZED,
            "missing_auth",
        ),
        (
            "agent",
            agent_caller(),
            StatusCode::UNAUTHORIZED,
            "route_not_permitted",
        ),
        (
            "confined browser",
            confined_browser(),
            StatusCode::FORBIDDEN,
            "browser_authority_refused",
        ),
        (
            "break-glass operator",
            Admission::Admitted(Caller::BreakGlass),
            StatusCode::SERVICE_UNAVAILABLE,
            "memory_unavailable",
        ),
    ] {
        let response = router
            .clone()
            .oneshot(
                Request::post(&path)
                    .extension(caller)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), expected_status, "{label} status");
        let (_, body) = answer(response).await;
        assert_eq!(body["code"], expected_code, "{label} response code");
        if expected_status == StatusCode::SERVICE_UNAVAILABLE {
            assert_eq!(
                body,
                json!({"code": "memory_unavailable", "detail": "Memory service unavailable"}),
                "{label} response body"
            );
        }
    }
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

/// Graph reads that use selectors and rebuild status for a managed browser.
mod managed_browser_reads_as_python {
    use super::*;

    const GRAPH: &str = "/api/memories/graph";
    const COUNTS: &str = "/api/memories/graph/counts";
    const ENTITIES: &str = "/api/memories/graph/entities";
    const NEIGHBORS: &str = "/api/memories/graph/entities/shared/neighbors";
    const SECOND_GLOBAL_MEMORY: &str = "00000000-0000-4000-8000-000000000004";
    const UNKNOWN_JOB: &str = "00000000-0000-4000-8000-00000000ffff";
    /// A second global entity beside `shared`, backed by a global memory: the global neighbor
    /// of `shared`, whose cross-scope neighbor is `own`.
    const SECOND_GLOBAL_SEED: &str = "MATCH (shared:_Entity {entity_key: 'shared'})
        CREATE
        (shared2:_Entity {entity_key: 'shared2', name: 'Second global entity', is_global: true, updated_at: 4}),
        (memory:Memory {memory_id: '00000000-0000-4000-8000-000000000004', is_global: true}),
        (shared2)-[:MENTIONED_IN]->(memory),
        (shared)-[:RELATED_TO {updated_at: 3}]->(shared2)";

    /// Fields drop in order: the router and context release the pool before the graph and
    /// the database go.
    struct Fixture {
        router: Router,
        context: FamilyContext,
        _graph: GraphFixture,
        _db: RunDatabase,
    }

    async fn fixture() -> Fixture {
        let db = database().await;
        let mut graph = GraphFixture::seed(&db);
        graph
            .client
            .query(SECOND_GLOBAL_SEED, None)
            .expect("seed the second global entity");
        let context = context(&db, graph.settings.clone());
        seed_memories(&context).await;
        context
            .serve_pool()
            .expect("fixture pool")
            .get()
            .await
            .expect("fixture connection")
            .batch_execute(&format!(
                "INSERT INTO memories (id, project_id, content, is_global, updated_at) VALUES
                     ('{SECOND_GLOBAL_MEMORY}', '{FOREIGN_PROJECT}', 'Second global memory', true, '2026-01-04 00:00:00Z');"
            ))
            .await
            .expect("back the second global entity");
        let router = graph_router(&context).await;
        Fixture {
            router,
            context,
            _graph: graph,
            _db: db,
        }
    }

    /// The operator's answer, after asserting the browser gets exactly the same one.
    async fn as_operator(router: &Router, path: &str) -> Value {
        let operator = get(router, path, Admission::Admitted(Caller::BreakGlass)).await;
        assert_eq!(operator.0, StatusCode::OK, "{path}: {}", operator.1);
        let browser = get(router, path, confined_browser()).await;
        assert_eq!(
            browser, operator,
            "the browser reads {path} as the operator"
        );
        operator.1
    }

    fn keys(rows: &Value, field: &str) -> Vec<String> {
        let mut keys: Vec<_> = rows
            .as_array()
            .expect("graph rows")
            .iter()
            .map(|row| row[field].as_str().expect("row key").to_owned())
            .collect();
        keys.sort();
        keys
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
    async fn graph_without_selector_reads_all_projects_for_the_browser() {
        let fixture = fixture().await;
        let operator = get(
            &fixture.router,
            GRAPH,
            Admission::Admitted(Caller::BreakGlass),
        )
        .await;
        assert_eq!(operator.0, StatusCode::OK);
        assert!(
            keys(&operator.1["memories"], "id").contains(&FOREIGN_MEMORY.to_owned()),
            "the operator still reads every project: {}",
            operator.1
        );
        assert_eq!(
            get(&fixture.router, GRAPH, confined_browser()).await,
            operator,
        );
    }

    #[tokio::test]
    async fn counts_without_selector_include_all_projects_for_the_browser() {
        let fixture = fixture().await;
        let (status, counts) = get(
            &fixture.router,
            COUNTS,
            Admission::Admitted(Caller::BreakGlass),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(counts["total_nodes"], 8, "every node is counted: {counts}");
        assert_eq!(
            counts["relationships"], 7,
            "every edge is counted: {counts}"
        );
        assert_eq!(
            get(&fixture.router, COUNTS, confined_browser()).await,
            (StatusCode::OK, counts),
        );
    }

    #[tokio::test]
    async fn entities_without_selector_read_global_rows() {
        let fixture = fixture().await;
        let entities = as_operator(&fixture.router, ENTITIES).await;
        assert_eq!(
            keys(&entities["entities"], "entity_key"),
            ["shared", "shared2"]
        );
    }

    #[tokio::test]
    async fn neighbors_without_selector_read_the_global_neighbor() {
        assert_relayed(NEIGHBORS);
        let fixture = fixture().await;
        let neighbors = as_operator(&fixture.router, NEIGHBORS).await;
        let relationships = neighbors["relationships"]
            .as_array()
            .expect("neighbor relationships");
        assert_eq!(relationships.len(), 1, "{neighbors}");
        assert_eq!(relationships[0]["source_key"], "shared");
        assert_eq!(relationships[0]["target_key"], "shared2");
        assert!(
            !keys(&neighbors["entities"], "entity_key").contains(&"own".to_owned()),
            "the cross-scope neighbor stays out of a global read: {neighbors}"
        );
    }

    const HIDDEN_MEMORY: &str = "00000000-0000-4000-8000-000000000005";
    const NEWER_OWN_MEMORY: &str = "00000000-0000-4000-8000-000000000006";
    /// `own` gains a newer active memory and a soft-deleted one; `stale`, its neighbor in the
    /// same project, is mentioned only by the soft-deleted memory.
    const BACKING_SEED: &str = "MATCH (own:_Entity {entity_key: 'own'})
        CREATE
        (stale:_Entity {entity_key: 'stale', name: 'Stale entity', project_id: '00000000-0000-4000-8000-0000000000a1', is_global: false, updated_at: 5}),
        (hidden:Memory {memory_id: '00000000-0000-4000-8000-000000000005', project_id: '00000000-0000-4000-8000-0000000000a1', is_global: false}),
        (newer:Memory {memory_id: '00000000-0000-4000-8000-000000000006', project_id: '00000000-0000-4000-8000-0000000000a1', is_global: false}),
        (stale)-[:MENTIONED_IN]->(hidden),
        (own)-[:MENTIONED_IN]->(hidden),
        (own)-[:MENTIONED_IN]->(newer),
        (own)-[:RELATED_TO {updated_at: 5}]->(stale)";

    /// The module fixture plus `BACKING_SEED` and its memory rows. The soft-deleted memory
    /// is the most recently updated, so only the active-row check keeps it off the cards.
    async fn backing_fixture() -> Fixture {
        let mut fixture = fixture().await;
        fixture
            ._graph
            .client
            .query(BACKING_SEED, None)
            .expect("seed the stale neighbor and own's extra backing");
        fixture
            .context
            .serve_pool()
            .expect("fixture pool")
            .get()
            .await
            .expect("fixture connection")
            .batch_execute(&format!(
                "INSERT INTO memories (id, project_id, content, is_global, updated_at, deleted_at) VALUES
                     ('{HIDDEN_MEMORY}', '{PROJECT}', 'Hidden memory', false, '2026-03-01 00:00:00Z', '2026-03-02 00:00:00Z'),
                     ('{NEWER_OWN_MEMORY}', '{PROJECT}', 'Newer own\n  memory', false, '2026-02-01 00:00:00Z', NULL);"
            ))
            .await
            .expect("back own and stale");
        fixture
    }

    /// The card fields of the entity with `key` among `rows`.
    fn card(rows: &Value, key: &str) -> (Value, Value) {
        let row = rows
            .as_array()
            .expect("graph rows")
            .iter()
            .find(|row| row["entity_key"] == key)
            .unwrap_or_else(|| panic!("no {key} entity in {rows}"));
        (row["memory_count"].clone(), row["memory_preview"].clone())
    }

    /// With a selector, neighbors keep the center's own and global targets and drop the
    /// foreign target and the one backed only by a soft-deleted memory, as Python's
    /// post-query active-backing filter does below the 50-row window.
    #[tokio::test]
    async fn neighbors_with_selector_keep_own_and_global_targets() {
        let fixture = backing_fixture().await;
        let path = format!("/api/memories/graph/entities/own/neighbors?project_id={PROJECT}");
        let neighbors = as_operator(&fixture.router, &path).await;
        assert_eq!(
            keys(&neighbors["entities"], "entity_key"),
            ["own", "shared"]
        );
        let edges: Vec<_> = neighbors["relationships"]
            .as_array()
            .expect("neighbor relationships")
            .iter()
            .map(|row| (row["source_key"].clone(), row["target_key"].clone()))
            .collect();
        assert_eq!(edges, [(json!("own"), json!("shared"))]);
        assert_eq!(
            card(&neighbors["entities"], "own"),
            (json!(2), json!("Newer own memory"))
        );
        assert_eq!(
            card(&neighbors["entities"], "shared"),
            (json!(1), json!("Global memory"))
        );
    }

    /// An entity card counts only distinct active backing memories and previews the most
    /// recently updated active one.
    #[tokio::test]
    async fn entity_cards_count_active_backing_and_preview_latest() {
        let fixture = backing_fixture().await;
        let path = format!("{ENTITIES}?project_id={PROJECT}");
        let entities = as_operator(&fixture.router, &path).await;
        assert_eq!(keys(&entities["entities"], "entity_key"), ["own"]);
        assert_eq!(
            card(&entities["entities"], "own"),
            (json!(2), json!("Newer own memory"))
        );
    }

    #[tokio::test]
    async fn graph_with_own_selector_reads_as_operator() {
        let fixture = fixture().await;
        let graph = as_operator(&fixture.router, &format!("{GRAPH}?project_id={PROJECT}")).await;
        let ids = keys(&graph["memories"], "id");
        assert!(ids.contains(&OWN_MEMORY.to_owned()), "{graph}");
        assert!(!ids.contains(&FOREIGN_MEMORY.to_owned()), "{graph}");
    }

    #[tokio::test]
    async fn counts_with_own_selector_read_as_operator() {
        let fixture = fixture().await;
        let counts = as_operator(&fixture.router, &format!("{COUNTS}?project_id={PROJECT}")).await;
        assert_eq!(
            (
                &counts["total_nodes"],
                &counts["memory_nodes"],
                &counts["entity_nodes"]
            ),
            (&json!(2), &json!(1), &json!(1)),
            "only the project's entity and memory are counted: {counts}"
        );
    }

    #[tokio::test]
    async fn entities_with_own_selector_read_project_rows_only() {
        let fixture = fixture().await;
        let entities =
            as_operator(&fixture.router, &format!("{ENTITIES}?project_id={PROJECT}")).await;
        assert_eq!(keys(&entities["entities"], "entity_key"), ["own"]);
    }

    #[tokio::test]
    async fn neighbors_with_own_selector_read_as_operator() {
        let fixture = fixture().await;
        let neighbors = as_operator(
            &fixture.router,
            &format!("{NEIGHBORS}?project_id={PROJECT}"),
        )
        .await;
        assert_eq!(
            neighbors,
            json!({"entities": [], "relationships": []}),
            "a project selector does not reach the global center"
        );
    }

    /// Graph reads and rebuild status use front-door project selector checks.
    #[test]
    fn browser_scope_serves_the_graph_reads() {
        let family: &dyn RouteFamily<()> = &gobby_memory::MEMORY;
        let scope = family.browser_scope().expect("the memory browser scope");
        for path in [GRAPH, COUNTS, ENTITIES, NEIGHBORS, REBUILD_STATUS] {
            assert_eq!(
                scope.object_scope(&Method::GET, path),
                Some(ObjectScope::ProjectSelector),
                "GET {path}"
            );
        }
        for path in [REBUILD, "/api/memories/graph/clear"] {
            assert_eq!(scope.object_scope(&Method::POST, path), None, "POST {path}");
        }
    }

    /// Lets rebuild preflight read while holding the worker's pending update until rollback.
    const LOCK: &str = "BEGIN; LOCK TABLE memories IN SHARE MODE";

    /// Starts a rebuild for `selector` as the operator.
    async fn start_job(router: &Router, selector: Option<&str>) -> String {
        let mut start = format!("{REBUILD}?background=true");
        if let Some(project) = selector {
            start.push_str(&format!("&project_id={project}"));
        }
        let (status, started) = request(
            router,
            Method::POST,
            &start,
            Admission::Admitted(Caller::BreakGlass),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "start rebuild: {started}");
        started["job_id"]
            .as_str()
            .expect("started job ID")
            .to_owned()
    }

    #[tokio::test]
    async fn status_without_project_selector_reads_all_jobs_for_the_browser() {
        assert_relayed(REBUILD_STATUS);
        let fixture = fixture().await;
        seed_rebuild_prompts(&fixture.context).await;
        let router = maintenance_fixture(&fixture.context);
        let idle = get(&router, REBUILD_STATUS, confined_browser()).await;
        assert_eq!(idle.0, StatusCode::OK);
        assert_eq!(idle.1["status"], "idle");
        let connection = fixture
            .context
            .serve_pool()
            .expect("fixture pool")
            .get()
            .await
            .expect("fixture connection");
        // Every answer is collected first, each lock released and each job drained, so one
        // mismatch cannot hide the rest of the matrix.
        let mut reads = Vec::new();
        for selector in [Some(PROJECT), Some(FOREIGN_PROJECT), None] {
            connection
                .batch_execute(LOCK)
                .await
                .expect("hold the rebuild query");
            let id = start_job(&router, selector).await;
            let explicit = format!("{REBUILD_STATUS}?job_id={id}");
            let unknown = format!("{REBUILD_STATUS}?job_id={UNKNOWN_JOB}");
            for (path, state) in [
                (REBUILD_STATUS, Some("running")),
                (explicit.as_str(), Some("running")),
                (unknown.as_str(), None),
            ] {
                reads.push(status_read(&router, selector, &id, path, state).await);
            }
            connection
                .batch_execute("ROLLBACK")
                .await
                .expect("release rebuild query");
            retained_job(&router, &id).await;
            for path in [REBUILD_STATUS, explicit.as_str()] {
                reads.push(status_read(&router, selector, &id, path, Some("completed")).await);
            }
        }
        for read in reads {
            let StatusRead {
                label,
                id,
                state,
                operator,
                browser,
            } = read;
            match state {
                Some(state) => {
                    assert_eq!(operator.0, StatusCode::OK, "{label}: {}", operator.1);
                    assert_eq!(operator.1["job_id"], id.as_str(), "{label}");
                    assert_eq!(operator.1["status"], state, "{label}");
                }
                None => assert_eq!(operator.0, StatusCode::NOT_FOUND, "{label}: {}", operator.1),
            }
            assert_eq!(browser, operator, "confined browser: {label}");
        }
    }

    /// One status read by the operator and by the browser, with the job state the operator
    /// should see, or `None` for an unknown job.
    struct StatusRead {
        label: String,
        id: String,
        state: Option<&'static str>,
        operator: (StatusCode, Value),
        browser: (StatusCode, Value),
    }

    async fn status_read(
        router: &Router,
        selector: Option<&str>,
        id: &str,
        path: &str,
        state: Option<&'static str>,
    ) -> StatusRead {
        StatusRead {
            label: format!("{path} for selector {selector:?} ({state:?})"),
            id: id.to_owned(),
            state,
            operator: get(router, path, Admission::Admitted(Caller::BreakGlass)).await,
            browser: get(router, path, confined_browser()).await,
        }
    }

    /// The operator's answer and those of an agent, an unauthenticated caller and a request
    /// the door sent without an admission, collected before any assertion.
    async fn gate_reads(router: &Router, path: &str) -> [(StatusCode, Value); 4] {
        [
            get(router, path, Admission::Admitted(Caller::BreakGlass)).await,
            get(router, path, agent_caller()).await,
            get(router, path, Admission::Unauthenticated).await,
            send(router, Method::GET, path, None).await,
        ]
    }

    /// Python's answer to each of `gate_reads`. Python's agent capability matrix lets an
    /// agent read graph counts and rebuild status (auth_service.py:158-159), as the operator
    /// does; it refuses every other graph read. Every route refuses the other two.
    async fn assert_read_gate(path: &str, answers: [(StatusCode, Value); 4], agent_reads: bool) {
        let forbidden = answer(Refusal::new(StatusCode::FORBIDDEN, None).into_response()).await;
        let unavailable = answer(
            Refusal::new(StatusCode::SERVICE_UNAVAILABLE, Some(ADMISSION_UNAVAILABLE))
                .into_response(),
        )
        .await;
        let unauthenticated = (
            StatusCode::UNAUTHORIZED,
            json!({"detail": "Authentication required"}),
        );
        let [operator, agent, anonymous, absent] = answers;
        if agent_reads {
            assert_eq!(operator.0, StatusCode::OK, "{path}: {}", operator.1);
            assert_eq!(agent, operator, "an agent reads {path} as the operator");
        } else {
            assert_eq!(agent, forbidden, "an agent is refused {path}");
        }
        assert_eq!(
            anonymous, unauthenticated,
            "an unauthenticated caller is refused {path}"
        );
        assert_eq!(
            absent, unavailable,
            "a read without an admission is refused {path}"
        );
    }

    #[tokio::test]
    async fn entities_refuse_other_classes_before_the_graph_read() {
        let db = database().await;
        let context = context(
            &db,
            json!({
                "databases.falkordb.host": "127.0.0.1",
                "databases.falkordb.port": 9,
                "databases.falkordb.password": "synthetic-unused-graph-password",
                "databases.falkordb.graph_name": "unreachable_graph",
            }),
        );
        let router = graph_router(&context).await;
        let answers = gate_reads(&router, ENTITIES).await;
        assert_eq!(
            [answers[1].0, answers[2].0],
            [StatusCode::FORBIDDEN, StatusCode::UNAUTHORIZED],
            "the agent and the unauthenticated caller are refused"
        );
        assert_read_gate(ENTITIES, answers, false).await;
    }

    #[tokio::test]
    async fn counts_admit_an_agent_and_refuse_other_classes() {
        let fixture = fixture().await;
        let answers = gate_reads(&fixture.router, COUNTS).await;
        assert_eq!(
            answers[1].1["total_nodes"], 8,
            "the agent reads the unfiltered counts"
        );
        assert_read_gate(COUNTS, answers, true).await;
    }

    #[tokio::test]
    async fn status_admits_an_agent_and_refuses_other_classes() {
        let fixture = fixture().await;
        seed_rebuild_prompts(&fixture.context).await;
        let router = maintenance_fixture(&fixture.context);
        let connection = fixture
            .context
            .serve_pool()
            .expect("fixture pool")
            .get()
            .await
            .expect("fixture connection");
        connection
            .batch_execute(LOCK)
            .await
            .expect("hold the rebuild query");
        let id = start_job(&router, Some(PROJECT)).await;
        let answers = gate_reads(&router, REBUILD_STATUS).await;
        connection
            .batch_execute("ROLLBACK")
            .await
            .expect("release rebuild query");
        retained_job(&router, &id).await;
        assert_eq!(
            answers[0].1["job_id"],
            id.as_str(),
            "the running job is read"
        );
        assert_read_gate(REBUILD_STATUS, answers, true).await;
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
        extensions.insert(gobby_memory::serve_handles::GraphGeneration(Arc::new(
            gobby_ai::llm::TextGenerationService::new(Arc::clone(&state)),
        )));
        extensions.insert(state);
        context_with(serving_pool(db), settings, 0, extensions)
    }

    const WAIVERS: &str = include_str!("fixtures/mem2/waivers.json");
    const FIXTURE_PASSWORD: &str = "mem2-test-only";
    const REINDEX: &str = "/api/memories/embeddings/reindex";
    const RECONCILE: &str = "/api/memories/reconcile";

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
        managed_browser_reads_as_python::seed_memories(context).await;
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

    async fn project_read_error(
        db: &RunDatabase,
        context: &FamilyContext,
        case_name: &str,
        path: &str,
    ) -> Result<(), String> {
        let case = waiver(case_name);
        fail_select(
            db,
            context,
            ReadSource::Projects,
            case["sentinel"].as_str().expect("injected error text"),
        )
        .await;
        let router = maintenance_fixture(context);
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
        let db = database().await;
        let vectors = VectorFixture::start(VectorOperation::None, "").await;
        let context = vectors.context(&db, json!({})).await;
        assert_eq!(
            project_read_error(
                &db,
                &context,
                "http_reindex",
                "/api/memories/embeddings/reindex"
            )
            .await,
            Ok(())
        );
    }

    #[tokio::test]
    async fn s4_http_invalidate() {
        let db = database().await;
        let context = context(&db, json!({}));
        assert_eq!(
            project_read_error(&db, &context, "http_invalidate", "/api/memories/invalidate").await,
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
        const SENTINEL: &str = "S4_MCP_GRAPH_SEARCH";
        let db = database().await;
        let mut graph = FailingGraph::start(SENTINEL.to_owned()).await;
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
        assert!(!body.to_string().contains(SENTINEL));
        assert_eq!(body, json!({"success": true, "results": []}));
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
        let sentinel = case["sentinel"].as_str().expect("sentinel");
        let db = database().await;
        let graph = FailingGraph::start(sentinel.to_owned()).await;
        let context = context(&db, graph.settings.clone());
        seed_rebuild_prompts(&context).await;
        if background {
            managed_browser_reads_as_python::seed_memories(&context).await;
            assert!(
                sentinel
                    .bytes()
                    .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
            );
            // Fail the reserved job's pending update after preflight has read the memories.
            fixture_ddl(
                &db,
                format!(
                    "CREATE FUNCTION fixture_graph_pending_error() RETURNS trigger LANGUAGE plpgsql AS $$
                     BEGIN RAISE EXCEPTION '{sentinel}'; END; $$;
                     CREATE TRIGGER fixture_graph_pending_error BEFORE UPDATE OF graph_processed
                     ON memories FOR EACH ROW EXECUTE FUNCTION fixture_graph_pending_error();"
                ),
            )
            .await;
        } else {
            fail_select(&db, &context, ReadSource::Memories, sentinel).await;
        }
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
        managed_browser_reads_as_python::seed_memories(&context).await;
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
        managed_browser_reads_as_python::seed_memories(&context).await;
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
        managed_browser_reads_as_python::seed_memories(&context).await;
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
        managed_browser_reads_as_python::seed_memories(&context).await;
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
