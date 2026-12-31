//! Memory maintenance parity against the recorded Python API and isolated stores.

use std::{
    collections::BTreeSet,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::State,
    http::{HeaderMap, Method, Request, StatusCode},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post as route_post, put},
};
use gobby_core::{
    admission::{
        Admission, AgentClaims, Caller, Confinement, LauncherScope, Refusal,
        grant::{GrantBearer, RuntimeGrantCaller},
    },
    config::EmbeddingConfig,
    embedding_generation::{
        CapturedEmbeddingConfig, EmbeddingGenerationSnapshot, EmbeddingGenerationState,
        EmbeddingServingSlot, serving_binding,
    },
    family::{
        ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, FramePublisher,
        PublishRefused, config_channel,
    },
    grant::{DirectConnections, managed_direct_grant},
    mcp::{ToolCaller, ToolContext},
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    schema::{SchemaRunner, schema_identity},
    write_fence::WriteFence,
};
use gobby_memory::mcp::mem2_tools::Mem2Tools;
use gobby_test_support::{
    database::{RunDatabase, start_migrated_run_database},
    hub_guard::{check_test_hub, database_url_for_tests},
};
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::Semaphore, task::JoinHandle, time::timeout};
use tower::ServiceExt;

const RECONCILE_DRY: &str =
    include_str!("../../../tests/contracts/v3/memory_reconcile_dry_run_ok.json");
const RECONCILE_INVALID: &str =
    include_str!("../../../tests/contracts/v3/memory_reconcile_dry_run_invalid.json");
const REINDEX: &str = include_str!("../../../tests/contracts/v3/memory_embeddings_reindex_ok.json");
const REINDEX_ABSENT: &str =
    include_str!("../../../tests/contracts/v3/memory_embeddings_reindex_absent_project.json");
const CROSSREFS: &str =
    include_str!("../../../tests/contracts/v3/memory_crossrefs_rebuild_reports_processed.json");
const CROSSREFS_EMPTY: &str =
    include_str!("../../../tests/contracts/v3/memory_crossrefs_rebuild_ok.json");
const INVALIDATE: &str = include_str!("../../../tests/contracts/v3/memory_invalidate_ok.json");
const INVALIDATE_ABSENT: &str = include_str!(
    "../../../tests/contracts/v3/memory_admission_post_api_memories_invalidate_api_key.json"
);
const GRAPH_CLEAR_ABSENT: &str = include_str!(
    "../../../tests/contracts/v3/memory_admission_post_api_memories_graph_clear_api_key.json"
);
const GRAPH_REBUILD_EMPTY: &str =
    include_str!("../../../tests/contracts/v3/memory_graph_rebuild_ok.json");
const GRAPH_REBUILD_INVALID: &str =
    include_str!("../../../tests/contracts/v3/memory_graph_rebuild_background_invalid.json");
const MCP_CROSSREFS: &str =
    include_str!("../../../tests/contracts/v3/memory_mcp_rebuild_crossrefs_ok.json");
const MCP_CROSSREFS_SEED: &str =
    include_str!("../../../tests/contracts/v3/seeds/memory_mcp_rebuild_crossrefs_ok.sql");
const MCP_REINDEX: &str =
    include_str!("../../../tests/contracts/v3/memory_mcp_reindex_embeddings_ok.json");
const CROSSREFS_SEED: &str = include_str!(
    "../../../tests/contracts/v3/seeds/memory_crossrefs_rebuild_reports_processed.sql"
);
const LIVE: &str = "9d28e546-58b4-4d6c-a6f9-7233cbb297a2";
const ORPHAN: &str = "614647b0-c37b-4b42-828f-726b8e4167a7";
const PROJECT: &str = "84422e6b-44c2-443a-a263-93ad18a93bbd";
const SECOND_PROJECT: &str = "773304b9-2156-4146-83c2-0479d99b5371";
const SEED: &str = "
    INSERT INTO projects (id, name)
    VALUES ('84422e6b-44c2-443a-a263-93ad18a93bbd', 'Maintenance fixture project');
    INSERT INTO memories (id, project_id, content, rationale)
    VALUES ('9d28e546-58b4-4d6c-a6f9-7233cbb297a2', '84422e6b-44c2-443a-a263-93ad18a93bbd',
            'A live memory awaiting its vector', 'Original rationale');";
const DEPLOYMENT: &str = "
    INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
    VALUES ('maintenance-fixture', 1, 'fixture');";
const BUDGET: Duration = Duration::from_secs(20);
const JOB_STATUS: &str = "/api/memories/graph/rebuild/status";
const SCROLL_FIXTURE_KEY: &str = "test-scroll-key";
const SCROLL_REDIRECT: &str = "/fixture/empty-scroll";
const LESSON_BACKFILL: &str = "/api/memories/backfill-unscoped-lessons";
const BACKFILL_SEED: &str = r#"
    INSERT INTO projects (id, name, deleted_at) VALUES
        ('84422e6b-44c2-443a-a263-93ad18a93bbd', 'Backfill owner', NULL),
        ('773304b9-2156-4146-83c2-0479d99b5371', 'Other owner', NULL),
        ('00000000-0000-4000-8000-0000000000d1', 'Deleted owner', now());
    INSERT INTO memories (id, project_id, content, memory_type, tags, updated_at)
    SELECT gen_random_uuid(), '84422e6b-44c2-443a-a263-93ad18a93bbd',
        'eligible ' || n, 'pattern', '["review-lesson","confirmed","preserve-me"]'::jsonb,
        '2020-01-01T00:00:00Z'::timestamptz
    FROM generate_series(1, 51) AS numbered(n);
    INSERT INTO memories (id, project_id, content, memory_type, tags, is_global, deleted_at, updated_at)
    SELECT gen_random_uuid(), owner::uuid, content, kind, tags::jsonb, is_global,
        CASE WHEN hidden THEN now() ELSE NULL END, '2020-01-01T00:00:00Z'::timestamptz
    FROM (VALUES
        ('84422e6b-44c2-443a-a263-93ad18a93bbd', 'own global', 'pattern', '["review-lesson","confirmed"]', true, false),
        ('773304b9-2156-4146-83c2-0479d99b5371', 'foreign local', 'pattern', '["review-lesson","confirmed"]', false, false),
        ('84422e6b-44c2-443a-a263-93ad18a93bbd', 'path scoped', 'pattern', '["review-lesson","confirmed","path:"]', false, false),
        ('84422e6b-44c2-443a-a263-93ad18a93bbd', 'already stamped', 'pattern', '["review-lesson","confirmed","scope:unscoped"]', false, false),
        ('84422e6b-44c2-443a-a263-93ad18a93bbd', 'plan domain', 'pattern', '["review-lesson","confirmed","lesson-domain:plan"]', false, false),
        ('84422e6b-44c2-443a-a263-93ad18a93bbd', 'unconfirmed', 'pattern', '["review-lesson"]', false, false),
        ('84422e6b-44c2-443a-a263-93ad18a93bbd', 'not a lesson', 'pattern', '["confirmed"]', false, false),
        ('84422e6b-44c2-443a-a263-93ad18a93bbd', 'wrong type', 'fact', '["review-lesson","confirmed"]', false, false),
        ('84422e6b-44c2-443a-a263-93ad18a93bbd', 'hidden lesson', 'pattern', '["review-lesson","confirmed"]', false, true)
    ) AS cases(owner, content, kind, tags, is_global, hidden);
"#;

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
        .expect("clone migrated database for memory maintenance");
        connect_readwrite_without_grant(database.url())
            .expect("connect to the isolated database")
            .batch_execute(DEPLOYMENT)
            .expect("seed the current deployment");
        database
    })
    .await
    .expect("join isolated database fixture")
}

async fn fixture(db: &RunDatabase, vectors: Option<&Vectors>) -> (Router, FamilyContext) {
    fixture_with_graph(db, vectors, None).await
}

async fn fixture_with_graph(
    db: &RunDatabase,
    vectors: Option<&Vectors>,
    graph_port: Option<u16>,
) -> (Router, FamilyContext) {
    let pool = Arc::new(
        Pool::build(
            db.url(),
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-memory-maintenance-test".into(),
                acquire_timeout: Duration::from_secs(2),
            },
        )
        .expect("build isolated memory pool")
        .with_fence(WriteFence::new("maintenance-fixture", 1)),
    );
    let mut extensions = Extensions::new();
    extensions.insert(gobby_memory::graph::MaintenanceCoordination::default());
    let mut epoch = ConfigEpoch::unpublished();
    if let Some(vectors) = vectors {
        let snapshot = EmbeddingGenerationSnapshot::read(&pool)
            .await
            .expect("read isolated generation");
        let api_base = format!("{}/v1", vectors.base);
        let mut settings = json!({
            "databases.qdrant.url": vectors.base,
            "databases.falkordb.graph_search": false,
            "ai.embeddings.api_base": api_base,
            "ai.embeddings.model": "fixture-model",
            "ai.embeddings.dim": 3,
        });
        {
            let state = vectors.state.lock().expect("mock state");
            if state.redirect_scroll {
                settings["databases.qdrant.api_key"] = json!(SCROLL_FIXTURE_KEY);
            }
            if state.crossref_match.is_some() {
                settings["memory.auto_crossref"] = json!(true);
            }
        }
        epoch = ConfigEpoch {
            revision: snapshot.revision,
            active_values: Arc::new(settings.as_object().expect("fixture values").clone()),
        };
        let binding = serving_binding(
            &snapshot,
            CapturedEmbeddingConfig {
                config: EmbeddingConfig {
                    api_base,
                    model: "fixture-model".into(),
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
            EmbeddingGenerationState::new(Arc::clone(&pool)).prepare_serving_lease(
                "a9712f04-13a8-4bd5-8c2f-22d0b6e9472d"
                    .parse()
                    .expect("fixture instance id"),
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
        extensions.insert_shared(slot);
    }
    if let Some(port) = graph_port {
        Arc::make_mut(&mut epoch.active_values).extend([
            ("databases.falkordb.host".into(), json!("127.0.0.1")),
            ("databases.falkordb.port".into(), json!(port)),
            (
                "databases.falkordb.password".into(),
                json!("fixture-password"),
            ),
            ("databases.falkordb.graph_search".into(), json!(true)),
        ]);
    }
    let (config_publisher, config) = config_channel(epoch);
    let context = FamilyContext::new(ContextParts {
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
    });
    (gobby_memory::graph::maintenance_fixture(&context), context)
}

async fn execute(db: &RunDatabase, sql: &'static str) {
    let url = db.url().to_owned();
    tokio::task::spawn_blocking(move || {
        connect_readwrite_without_grant(&url)
            .expect("connect to the private fixture database")
            .batch_execute(sql)
            .expect("seed the private fixture database");
    })
    .await
    .expect("join private seed task");
}

async fn post(router: &Router, path: &str) -> (StatusCode, Option<Value>) {
    request(router, Method::POST, path).await
}

async fn request(router: &Router, method: Method, path: &str) -> (StatusCode, Option<Value>) {
    request_as(
        router,
        method,
        path,
        Some(Admission::Admitted(Caller::BreakGlass)),
    )
    .await
}

async fn request_as(
    router: &Router,
    method: Method,
    path: &str,
    admission: Option<Admission>,
) -> (StatusCode, Option<Value>) {
    let mut request = Request::builder().method(method).uri(path);
    if let Some(admission) = admission {
        request = request.extension(admission);
    }
    let request = request
        .body(Body::empty())
        .expect("build maintenance request");
    let response = timeout(BUDGET, router.clone().oneshot(request))
        .await
        .expect("maintenance fixture request deadline")
        .expect("send fixture request");
    let (parts, body) = response.into_parts();
    let bytes = to_bytes(body, usize::MAX)
        .await
        .expect("read maintenance response");
    (parts.status, serde_json::from_slice(&bytes).ok())
}

#[tokio::test]
async fn backfill_stamps_only_eligible_lessons_and_journals_actual_changes() {
    let db = database().await;
    execute(&db, BACKFILL_SEED).await;
    let (router, context) = fixture(&db, None).await;
    let before = backfill_state(&context).await;
    let scoped = format!("{LESSON_BACKFILL}?project_id={PROJECT}");

    let (status, _) = request_as(&router, Method::POST, &scoped, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    for (selector, expected) in [
        ("", StatusCode::UNPROCESSABLE_ENTITY),
        ("not-a-uuid", StatusCode::UNPROCESSABLE_ENTITY),
        (
            "00000000-0000-4000-8000-0000000000d0",
            StatusCode::NOT_FOUND,
        ),
        (
            "00000000-0000-4000-8000-0000000000d1",
            StatusCode::NOT_FOUND,
        ),
    ] {
        let path = format!("{LESSON_BACKFILL}?project_id={selector}");
        assert_eq!(post(&router, &path).await.0, expected, "{selector}");
    }
    assert_eq!(backfill_state(&context).await, before);

    execute(
        &db,
        "CREATE FUNCTION reject_backfill_ledger() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN RAISE EXCEPTION 'fixture ledger refusal'; END;
         $$;
         CREATE TRIGGER reject_backfill_ledger BEFORE INSERT ON embedding_projection_changes
             FOR EACH ROW EXECUTE FUNCTION reject_backfill_ledger();",
    )
    .await;
    let (status, body) = post(&router, &scoped).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body,
        Some(json!({"detail": "Review lesson backfill failed"}))
    );
    assert_eq!(backfill_state(&context).await, before);
    execute(
        &db,
        "DROP TRIGGER reject_backfill_ledger ON embedding_projection_changes;
         DROP FUNCTION reject_backfill_ledger();",
    )
    .await;

    assert_eq!(
        post(&router, &scoped).await,
        (StatusCode::OK, Some(json!({"stamped": 51})))
    );
    assert_eq!(
        post(&router, &scoped).await,
        (StatusCode::OK, Some(json!({"stamped": 0})))
    );
    assert_backfill_state(&context, &before, |name| name.starts_with("eligible ")).await;

    let (first, second) = tokio::join!(
        post(&router, LESSON_BACKFILL),
        post(&router, LESSON_BACKFILL)
    );
    let mut counts = [first, second].map(|(status, body)| {
        assert_eq!(status, StatusCode::OK, "{body:?}");
        body.unwrap()["stamped"].as_u64().expect("stamped count")
    });
    counts.sort_unstable();
    assert_eq!(counts, [0, 2]);
    assert_backfill_state(&context, &before, |name| {
        name.starts_with("eligible ") || matches!(name, "own global" | "foreign local")
    })
    .await;
}

async fn backfill_state(context: &FamilyContext) -> (Value, Value) {
    let connection = context.serve_pool().unwrap().get().await.unwrap();
    let row = connection.query_one(
        "SELECT (SELECT jsonb_object_agg(content, to_jsonb(m) - 'tags_text') FROM memories m)::text,
                (SELECT COALESCE(jsonb_agg(jsonb_build_array(source_id, is_tombstone)
                    ORDER BY source_id), '[]'::jsonb) FROM embedding_projection_changes
                    WHERE source_kind = 'memory')::text",
        &[],
    ).await.unwrap();
    (
        serde_json::from_str(row.get(0)).unwrap(),
        serde_json::from_str(row.get(1)).unwrap(),
    )
}

async fn assert_backfill_state(
    context: &FamilyContext,
    before: &(Value, Value),
    stamped: impl Fn(&str) -> bool,
) {
    let (mut actual, ledger) = backfill_state(context).await;
    let mut expected = before.0.clone();
    let mut entries = Vec::new();
    for (name, row) in expected.as_object_mut().unwrap() {
        if stamped(name) {
            assert_ne!(actual[name]["updated_at"], row["updated_at"], "{name}");
            actual[name]["updated_at"] = row["updated_at"].clone();
            row["tags"]
                .as_array_mut()
                .unwrap()
                .push(json!("scope:unscoped"));
            entries.push(json!([row["id"], false]));
        }
    }
    entries.sort_by(|left, right| left[0].as_str().cmp(&right[0].as_str()));
    assert_eq!(actual, expected);
    assert_eq!(ledger, json!(entries));
}

#[tokio::test]
async fn maintenance_writes_require_operator_admission() {
    let db = Arc::new(database().await);
    execute(&db, SEED).await;
    let vectors = Vectors::start(Arc::clone(&db), &[LIVE]).await;
    let (router, _) = fixture(&db, Some(&vectors)).await;
    let agent = AgentClaims {
        kind: "session".into(),
        session_id: "625ae64d-c956-4d15-a5b6-ddde2992c303".into(),
        project_id: PROJECT.into(),
        machine_id: "maintenance-fixture".into(),
        agent_run_id: None,
        managed_execution_id: None,
        iat: 0,
        exp: i64::MAX,
    };
    let grant = managed_direct_grant(
        PROJECT,
        &agent.machine_id,
        &DirectConnections::postgres("postgresql://grant@127.0.0.1:1/grant"),
    );
    let rejected = Refusal::new(StatusCode::UNAUTHORIZED, Some("test_credential_rejected"));
    let callers = [
        ("absent", None, StatusCode::UNAUTHORIZED, "missing_auth"),
        (
            "unauthenticated",
            Some(Admission::Unauthenticated),
            StatusCode::UNAUTHORIZED,
            "missing_auth",
        ),
        (
            "rejected credential",
            Some(Admission::Rejected(rejected)),
            StatusCode::UNAUTHORIZED,
            "test_credential_rejected",
        ),
        (
            "confined browser",
            Some(Admission::Admitted(Caller::BrowserConfined(Confinement {
                user_id: "maintenance-fixture-user".into(),
                project_id: PROJECT.into(),
                session_id: Some(agent.session_id.clone()),
                run_id: None,
                expires_at: i64::MAX,
            }))),
            StatusCode::FORBIDDEN,
            "browser_authority_refused",
        ),
    ];
    let other_callers = [
        ("agent", Caller::Agent(agent.clone())),
        ("agent renewal", Caller::AgentRenewal(agent.clone())),
        (
            "runtime grant",
            Caller::RuntimeGrant(Box::new(RuntimeGrantCaller {
                principal: grant.principal.clone(),
                grant,
                bearer: GrantBearer::Agent(agent),
            })),
        ),
        (
            "internal",
            Caller::Internal {
                family: "other",
                on_behalf: None,
            },
        ),
        (
            "daemon owned",
            Caller::DaemonOwned {
                pipeline_execution_id: None,
                launcher: LauncherScope::unbound(),
            },
        ),
    ];
    let refusals = callers
        .into_iter()
        .chain(other_callers.map(|(name, caller)| {
            (
                name,
                Some(Admission::Admitted(caller)),
                StatusCode::UNAUTHORIZED,
                "route_not_permitted",
            )
        }));
    let repair_intent = has_repair_intent(&db).await;
    let prior_job = request(&router, Method::GET, JOB_STATUS).await;
    // Malformed queries exercise each handler without starting a competing job.
    // Missing, well-formed project IDs have a separate Python parity test.
    let operator_controls = [
        (
            "/api/memories/reconcile?dry_run=invalid",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "/api/memories/embeddings/reindex?project_id=missing-project",
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
        (
            "/api/memories/crossrefs/rebuild?project_id=missing-project",
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
        (
            "/api/memories/invalidate?project_id=missing-project",
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
        (
            "/api/memories/graph/rebuild?project_id=missing-project",
            StatusCode::NOT_FOUND,
        ),
        (
            "/api/memories/graph/clear?project_id=missing-project",
            StatusCode::NOT_FOUND,
        ),
    ];
    let mut differences = Vec::new();
    for (caller, admission, expected_status, code) in refusals {
        for (path, _) in operator_controls {
            let (status, body) = request_as(&router, Method::POST, path, admission.clone()).await;
            let response_code = body.as_ref().and_then(|body| body["code"].as_str());
            if status != expected_status || response_code != Some(code) {
                differences.push(format!(
                    "{path} ({caller}) expected {expected_status} {code}, received {status} {body:?}"
                ));
            }
        }
    }
    if has_repair_intent(&db).await != repair_intent {
        differences.push("a refused call changed SQL repair intent".into());
    }
    if request(&router, Method::GET, JOB_STATUS).await != prior_job {
        differences.push("a refused call changed graph job status".into());
    }
    {
        let effects = vectors.state.lock().expect("mock state");
        if effects.embedding_calls != 0 || !effects.mutations.is_empty() {
            differences.push("a refused call touched the embedding or vector service".into());
        }
    }

    let api_key = Admission::Admitted(Caller::ApiKey {
        user_id: "maintenance-fixture-user".into(),
        machine_id: "maintenance-fixture".into(),
        key_id: "maintenance-fixture-key".into(),
    });
    for (path, handler_status) in operator_controls {
        let (status, body) = request_as(&router, Method::POST, path, Some(api_key.clone())).await;
        if status != handler_status
            || !body
                .as_ref()
                .is_some_and(|body| body.get("detail").is_some())
        {
            differences.push(format!("ApiKey control {path}: {status} {body:?}"));
        }
    }
    let (status, body) = request_as(
        &router,
        Method::POST,
        "/api/memories/reconcile?dry_run=true",
        Some(Admission::Admitted(Caller::Browser {
            user_id: "maintenance-fixture-user".into(),
        })),
    )
    .await;
    if status != StatusCode::OK {
        differences.push(format!("Browser control: {status} {body:?}"));
    }
    let (status, body) = post(&router, "/api/memories/reconcile?dry_run=true").await;
    if status != StatusCode::OK {
        differences.push(format!("BreakGlass control: {status} {body:?}"));
    }
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}

#[derive(Default)]
struct VectorState {
    redirect_scroll: bool,
    authenticated_scrolls: usize,
    scroll_page_size: Option<usize>,
    collection_missing: bool,
    collection_conflict: bool,
    collection_requests: Vec<&'static str>,
    collection_read_gate: Option<Arc<VectorGate>>,
    points: BTreeSet<String>,
    scrolls: Vec<Value>,
    mutations: Vec<&'static str>,
    embedding_calls: usize,
    reject_upserts: bool,
    during_embedding: Option<&'static str>,
    gate: Option<Arc<VectorGate>>,
    first_delete_gate: Option<Arc<VectorGate>>,
    crossref_match: Option<CrossrefMatch>,
}

#[derive(Clone, Copy)]
struct CrossrefMatch {
    source: &'static str,
    target: &'static str,
}

struct VectorGate {
    entered: Semaphore,
    release: Semaphore,
}

impl VectorGate {
    async fn wait_for_entry(&self) {
        timeout(BUDGET, self.entered.acquire())
            .await
            .expect("vector request reached its gate")
            .expect("fixture gate is open")
            .forget();
    }
}

struct Vectors {
    base: String,
    state: Arc<Mutex<VectorState>>,
    server: JoinHandle<()>,
}

impl Vectors {
    async fn start(db: Arc<RunDatabase>, points: &[&str]) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind private vector fixture");
        let base = format!(
            "http://{}",
            listener.local_addr().expect("private vector address")
        );
        let state = Arc::new(Mutex::new(VectorState {
            points: points.iter().map(|id| (*id).to_owned()).collect(),
            ..VectorState::default()
        }));
        let app = Router::new()
            .route(
                "/v1/embeddings",
                route_post(move |State(state): State<Arc<Mutex<VectorState>>>| {
                    let db = Arc::clone(&db);
                    async move {
                        let (during, gate) = {
                            let mut data = state.lock().expect("mock state");
                            data.embedding_calls += 1;
                            (data.during_embedding.take(), data.gate.clone())
                        };
                        if let Some(gate) = gate {
                            gate.entered.add_permits(1);
                            gate.release
                                .acquire()
                                .await
                                .expect("fixture release gate")
                                .forget();
                        }
                        if let Some(sql) = during {
                            execute(&db, sql).await;
                        }
                        Json(json!({"data": [{"index": 0, "embedding": [1.0, 0.0, 0.0]}]}))
                    }
                }),
            )
            .route(
                "/collections/{collection}",
                get(vector_collection_schema).put(vector_create_collection),
            )
            .route(
                "/collections/{collection}/points/scroll",
                route_post(vector_scroll),
            )
            .route(
                SCROLL_REDIRECT,
                route_post(|| async {
                    Json(json!({"result": {"points": [], "next_page_offset": null}}))
                }),
            )
            .route(
                "/collections/{collection}/points",
                put(vector_upsert).post(vector_retrieve),
            )
            .route(
                "/collections/{collection}/points/delete",
                route_post(vector_delete),
            )
            .route(
                "/collections/{collection}/points/search",
                route_post(vector_search),
            )
            .with_state(Arc::clone(&state));
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("serve mock vector store")
        });
        Self {
            base,
            state,
            server,
        }
    }
}

impl Drop for Vectors {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn vector_collection_schema(State(state): State<Arc<Mutex<VectorState>>>) -> Response {
    let (missing, gate) = {
        let mut state = state.lock().expect("mock state");
        state.collection_requests.push("GET");
        (state.collection_missing, state.collection_read_gate.take())
    };
    if let Some(gate) = gate {
        gate.entered.add_permits(1);
        gate.release
            .acquire()
            .await
            .expect("schema read release")
            .forget();
    }
    if missing {
        return StatusCode::NOT_FOUND.into_response();
    }
    Json(json!({"result": {"config": {"params": {
        "vectors": {"size": 3, "distance": "Cosine"},
    }}}}))
    .into_response()
}

async fn vector_create_collection(
    State(state): State<Arc<Mutex<VectorState>>>,
    Json(body): Json<Value>,
) -> StatusCode {
    assert_eq!(body["vectors"], json!({"size": 3, "distance": "Cosine"}));
    let mut state = state.lock().expect("mock state");
    state.collection_requests.push("PUT");
    state.collection_missing = false;
    if state.collection_conflict {
        StatusCode::CONFLICT
    } else {
        StatusCode::OK
    }
}

async fn vector_scroll(
    State(state): State<Arc<Mutex<VectorState>>>,
    headers: HeaderMap,
    Json(payload): Json<Value>,
) -> Response {
    let mut state = state.lock().expect("mock state");
    state.scrolls.push(payload.clone());
    if state.redirect_scroll {
        if headers.get("api-key").and_then(|key| key.to_str().ok()) == Some(SCROLL_FIXTURE_KEY) {
            state.authenticated_scrolls += 1;
        }
        return Redirect::temporary(SCROLL_REDIRECT).into_response();
    }
    let offset = payload["offset"].as_str();
    let mut ids = state
        .points
        .iter()
        .skip_while(|id| offset.is_some_and(|offset| id.as_str() < offset));
    let points = ids
        .by_ref()
        .take(state.scroll_page_size.unwrap_or(1))
        .map(|id| json!({"id": id}))
        .collect::<Vec<_>>();
    Json(json!({"result": {"points": points, "next_page_offset": ids.next()}, "status": "ok"}))
        .into_response()
}

async fn vector_search(
    State(state): State<Arc<Mutex<VectorState>>>,
    Json(payload): Json<Value>,
) -> Json<Value> {
    let matched = state.lock().expect("mock state").crossref_match;
    let result = match matched {
        Some(pair) if payload["vector"] == json!([1.0, 0.0, 0.0]) => {
            json!([{"id": pair.target, "score": 0.5}])
        }
        Some(pair) if payload["vector"] == json!([0.0, 1.0, 0.0]) => {
            json!([{"id": pair.source, "score": 0.75}])
        }
        _ => json!([]),
    };
    Json(json!({"result": result, "status": "ok"}))
}

async fn vector_retrieve(
    State(state): State<Arc<Mutex<VectorState>>>,
    Json(payload): Json<Value>,
) -> Json<Value> {
    let state = state.lock().expect("mock state");
    let result = match state.crossref_match {
        Some(pair)
            if state.points.contains(pair.target)
                && payload["ids"] == json!([pair.target])
                && payload["with_vector"] == true =>
        {
            json!([{"id": pair.target, "vector": [0.0, 1.0, 0.0]}])
        }
        _ => json!([]),
    };
    Json(json!({"result": result, "status": "ok"}))
}

async fn vector_upsert(
    State(state): State<Arc<Mutex<VectorState>>>,
    Json(payload): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let mut state = state.lock().expect("mock state");
    if state.reject_upserts {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"status": "fixture fault"})),
        );
    }
    for point in payload["points"].as_array().expect("upsert points") {
        state
            .points
            .insert(point["id"].as_str().expect("point ID").to_owned());
    }
    state.mutations.push("upsert");
    (
        StatusCode::OK,
        Json(json!({"result": {"status": "completed"}})),
    )
}

async fn vector_delete(
    State(state): State<Arc<Mutex<VectorState>>>,
    Json(payload): Json<Value>,
) -> Json<Value> {
    let gate = {
        let mut state = state.lock().expect("mock state");
        if let Some(points) = payload["points"].as_array() {
            for point in points {
                state
                    .points
                    .remove(point.as_str().expect("delete point ID"));
            }
            state.mutations.push("delete");
        } else {
            state.points.clear();
            state.mutations.push("clear");
        }
        state.first_delete_gate.take()
    };
    if let Some(gate) = gate {
        gate.entered.add_permits(1);
        gate.release
            .acquire()
            .await
            .expect("delete release")
            .forget();
    }
    Json(json!({"result": {"status": "completed"}}))
}

async fn compare(
    router: &Router,
    recording: &str,
    supplemental_fields: &[(&str, Value)],
    differences: &mut Vec<String>,
) {
    let fixture: Value = serde_json::from_str(recording).expect("parse Python capture");
    let request = &fixture["request"];
    let route = request["path"].as_str().expect("recorded route");
    let query = request["query"]
        .as_object()
        .expect("recorded query parameters")
        .iter()
        .map(|(key, value)| format!("{key}={}", value.as_str().expect("recorded query value")))
        .collect::<Vec<_>>()
        .join("&");
    let path = if query.is_empty() {
        route.to_owned()
    } else {
        format!("{route}?{query}")
    };
    let expected = &fixture["response"];
    let status = expected["status"].as_u64().expect("recorded status");
    let mut body = expected["body"].clone();
    if route == "/api/memories/reconcile" && status == 200 {
        // The dry-run corpus enables both stores. This replay uses the same
        // empty hub with both secondary stores disabled.
        for key in ["qdrant", "falkordb"] {
            body[key]
                .as_object_mut()
                .expect("store report")
                .remove("total");
        }
    }
    for (key, value) in supplemental_fields {
        body[*key] = value.clone();
    }
    let actual = post(router, &path).await;
    if u64::from(actual.0.as_u16()) != status || actual.1.as_ref() != Some(&body) {
        differences.push(format!(
            "{route}: expected {status} {body}, got {} {:?}",
            actual.0, actual.1
        ));
    }
}

async fn compare_mcp(
    context: &FamilyContext,
    recording: &str,
    supplemental_fields: &[(&str, Value)],
    differences: &mut Vec<String>,
) {
    let fixture: Value = serde_json::from_str(recording).expect("parse Python MCP capture");
    let invocation = &fixture["invocation"];
    let tool = invocation["tool"].as_str().expect("recorded tool");
    let expected = &fixture["response"];
    let mut expected = expected.clone();
    for (key, value) in supplemental_fields {
        expected["result"][*key] = value.clone();
    }
    let actual =
        gobby_memory::graph::maintenance_tool_fixture(context, tool, &invocation["arguments"])
            .await
            .map(|mut response| {
                if invocation["transport"] == "rest"
                    && response["success"] == true
                    && let Some(payload) = response.as_object_mut()
                {
                    payload.remove("success");
                    return json!({"success": true, "result": payload});
                }
                response
            });
    if actual.as_ref() != Some(&expected) {
        differences.push(format!("{tool}: expected {expected}, got {actual:?}"));
    }
}

#[tokio::test]
async fn reconcile_and_reindex_match_python() {
    let db = Arc::new(database().await);
    let (unconfigured, _) = fixture(&db, None).await;
    let mut differences = Vec::new();
    for case in [RECONCILE_DRY, RECONCILE_INVALID] {
        compare(&unconfigured, case, &[], &mut differences).await;
    }
    let empty_vectors = Vectors::start(Arc::clone(&db), &[]).await;
    let (configured, context) = fixture(&db, Some(&empty_vectors)).await;
    compare(&configured, REINDEX, &[], &mut differences).await;
    compare(&configured, REINDEX_ABSENT, &[], &mut differences).await;
    compare_mcp(&context, MCP_REINDEX, &[], &mut differences).await;
    assert!(
        differences.is_empty(),
        "Python reconcile and reindex parity:\n{}",
        differences.join("\n")
    );
    drop(configured);
    drop(context);
    drop(empty_vectors);
    execute(&db, SEED).await;
    let vectors = Vectors::start(Arc::clone(&db), &[ORPHAN]).await;
    let (configured, _) = fixture(&db, Some(&vectors)).await;
    let dry = successful_report(&configured, "/api/memories/reconcile?dry_run=true").await;
    assert_eq!(dry["storage_count"], 1);
    assert_eq!(
        dry["qdrant"],
        json!({
            "orphans_found": 1, "orphans_deleted": 0, "missing_found": 1, "missing_embedded": 0,
            "stale_found": 0, "stale_reindexed": 0, "errors": 0, "total": 1,
        })
    );
    {
        let mut state = vectors.state.lock().expect("mock state");
        assert_eq!(state.points, BTreeSet::from([ORPHAN.to_owned()]));
        assert!(state.mutations.is_empty());
        assert_eq!(state.embedding_calls, 0);
        assert!(state.scrolls.iter().all(|request| {
            request["with_payload"] == false && request["with_vector"] == false
        }));
        state.reject_upserts = true;
    }
    let interrupted = successful_report(&configured, "/api/memories/reconcile").await;
    assert_eq!(interrupted["qdrant"]["missing_embedded"], 0);
    assert_eq!(interrupted["qdrant"]["errors"], 1);
    assert_eq!(interrupted["qdrant"]["orphans_deleted"], 1);
    let public = interrupted.to_string();
    assert!(!public.contains("fixture fault"), "{public}");
    assert!(!public.contains(&vectors.base), "{public}");
    {
        let mut state = vectors.state.lock().expect("mock state");
        assert!(state.points.is_empty());
        state.reject_upserts = false;
    }
    let repaired = successful_report(&configured, "/api/memories/reconcile").await;
    assert_eq!(repaired["qdrant"]["missing_found"], 1);
    assert_eq!(repaired["qdrant"]["missing_embedded"], 1);
    assert_eq!(repaired["qdrant"]["errors"], 0);
    assert_eq!(
        vectors.state.lock().expect("mock state").points,
        BTreeSet::from([LIVE.to_owned()])
    );

    const REINDEX_PATH: &str = "/api/memories/embeddings/reindex";
    let before = vectors.state.lock().expect("mock state").embedding_calls;
    let (first, second) = tokio::join!(
        successful_report(&configured, REINDEX_PATH),
        successful_report(&configured, REINDEX_PATH),
    );
    let expected = json!({
        "success": true, "total_memories": 1, "embeddings_generated": 1, "skipped": false,
    });
    assert_eq!(first, expected);
    assert_eq!(second, expected);
    assert_eq!(
        vectors.state.lock().expect("mock state").embedding_calls,
        before + 1
    );
    let skipped = successful_report(&configured, REINDEX_PATH).await;
    assert_eq!(skipped["skipped"], true);
    assert_eq!(skipped["skip_reason"], "source_snapshot_unchanged");
}

#[tokio::test]
async fn native_mcp_reindex_writes_live_memory() {
    let db = Arc::new(database().await);
    let vectors = Vectors::start(Arc::clone(&db), &[]).await;
    let (_, family) = fixture(&db, Some(&vectors)).await;
    let memory = Mem2Tools::new(family);
    let caller = ToolContext {
        project_id: Some(PROJECT.into()),
        caller: Some(ToolCaller::ApiKey {
            user_id: "fixture-user".into(),
        }),
        ..ToolContext::default()
    };
    let recording: Value = serde_json::from_str(MCP_REINDEX).expect("Python MCP reindex recording");
    let tool = recording["invocation"]["tool"].as_str().expect("tool name");
    let arguments = &recording["invocation"]["arguments"];
    let mut expected = recording["response"]["result"].clone();
    expected["success"] = recording["response"]["success"].clone();

    let empty = timeout(BUDGET, memory.invoke(tool, &caller, arguments.clone()))
        .await
        .expect("empty MCP reindex deadline")
        .expect("empty MCP reindex");
    assert_eq!(empty, expected);
    assert!(vectors.state.lock().expect("mock state").points.is_empty());

    execute(&db, SEED).await;
    let indexed = timeout(BUDGET, memory.invoke(tool, &caller, arguments.clone()))
        .await
        .expect("seeded MCP reindex deadline")
        .expect("seeded MCP reindex");
    expected["total_memories"] = json!(1);
    expected["embeddings_generated"] = json!(1);
    assert_eq!(indexed, expected);

    let state = vectors.state.lock().expect("mock state");
    assert_eq!(state.embedding_calls, 1);
    assert_eq!(state.points, BTreeSet::from([LIVE.to_owned()]));
}

#[tokio::test]
async fn native_mcp_crossrefs_rebuild_persists_edge() {
    const SOURCE: &str = "cbffff03-5930-5b75-b5cf-de39db32468e";
    const TARGET: &str = "fe38cedf-b2b1-46ca-b4a7-f35be1247bbb";
    const EDGES: &str = "SELECT source_id::text, target_id::text, similarity FROM memory_crossrefs";

    let recording: Value =
        serde_json::from_str(MCP_CROSSREFS).expect("Python MCP crossrefs recording");
    let tool = recording["invocation"]["tool"].as_str().expect("tool name");
    let mut arguments = recording["invocation"]["arguments"].clone();
    let project = arguments["project_id"]
        .as_str()
        .expect("recorded project")
        .to_owned();
    arguments["limit"] = json!(1);

    let db = Arc::new(database().await);
    let vectors = Vectors::start(Arc::clone(&db), &[SOURCE, TARGET]).await;
    vectors.state.lock().expect("mock state").crossref_match = Some(CrossrefMatch {
        source: SOURCE,
        target: TARGET,
    });
    let (_, family) = fixture(&db, Some(&vectors)).await;
    let pool = family.serve_pool().expect("fixture pool");
    let conn = pool.get().await.expect("fixture database connection");
    conn.execute(
        "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'Cross-reference fixture')",
        &[&project],
    )
    .await
    .expect("seed recorded project");
    execute(&db, MCP_CROSSREFS_SEED).await;
    conn.execute(
        "INSERT INTO memories (id, project_id, content, updated_at, vector_needs_reindex)
         VALUES ($1::text::uuid, $2::text::uuid, 'Synthetic stored match', '2025-01-01', false)",
        &[&TARGET, &project],
    )
    .await
    .expect("seed older eligible target");
    assert!(
        conn.query(EDGES, &[])
            .await
            .expect("initial crossrefs")
            .is_empty()
    );

    let caller = ToolContext {
        project_id: Some(project),
        caller: Some(ToolCaller::ApiKey {
            user_id: "fixture-user".into(),
        }),
        ..ToolContext::default()
    };
    let memory = Mem2Tools::new(family);
    let result = timeout(BUDGET, memory.invoke(tool, &caller, arguments.clone()))
        .await
        .expect("MCP crossrefs deadline")
        .expect("native MCP crossrefs");
    let mut expected = recording["response"]["result"].clone();
    expected["success"] = recording["response"]["success"].clone();
    expected["crossrefs_created"] = json!(1);
    assert_eq!(result, expected);

    let edge = conn
        .query_one(EDGES, &[])
        .await
        .expect("one persisted edge");
    assert_eq!(edge.get::<_, &str>(0), SOURCE);
    assert_eq!(edge.get::<_, &str>(1), TARGET);
    assert_eq!(edge.get::<_, f32>(2), 0.75);

    execute(
        &db,
        "
        CREATE FUNCTION reject_crossref_write() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN RAISE EXCEPTION 'fixture crossref failure'; END; $$;
        CREATE TRIGGER reject_crossref_write BEFORE INSERT OR DELETE ON memory_crossrefs
        FOR EACH STATEMENT EXECUTE FUNCTION reject_crossref_write();
    ",
    )
    .await;
    let result = timeout(BUDGET, memory.invoke(tool, &caller, arguments))
        .await
        .expect("failed MCP crossrefs deadline")
        .expect("native MCP crossrefs report");
    expected["crossrefs_created"] = json!(0);
    expected["crossrefs_failed"] = json!(1);
    assert_eq!(result, expected);
}

async fn successful_report(router: &Router, path: &str) -> Value {
    let (status, body) = post(router, path).await;
    assert_eq!(status, StatusCode::OK, "{path}: {body:?}");
    body.expect("maintenance report JSON")
}

#[tokio::test]
async fn reindex_losing_its_lease_leaves_vectors_and_repair_intent_untouched() {
    let db = Arc::new(database().await);
    execute(&db, SEED).await;
    execute(&db, "UPDATE memories SET vector_needs_reindex = true").await;
    let vectors = Vectors::start(Arc::clone(&db), &[ORPHAN]).await;
    let (router, context) = fixture(&db, Some(&vectors)).await;
    let gate = Arc::new(VectorGate {
        entered: Semaphore::new(0),
        release: Semaphore::new(0),
    });
    vectors.state.lock().expect("mock state").gate = Some(Arc::clone(&gate));

    let run = tokio::spawn(async move {
        post(
            &router,
            &format!("/api/memories/embeddings/reindex?project_id={PROJECT}"),
        )
        .await
    });
    gate.wait_for_entry().await;
    context.serve_pool().expect("fixture pool").revoke_fence();
    gate.release.add_permits(1);

    let (status, body) = timeout(BUDGET, run)
        .await
        .expect("reindex finishes after lease loss")
        .expect("join reindex request");
    assert_eq!(status, StatusCode::OK, "{body:?}");
    let report = body.expect("reindex failure report");
    assert_eq!(report["success"], false, "{report}");
    assert!(has_repair_intent(&db).await);
    let state = vectors.state.lock().expect("mock state");
    assert_eq!(state.embedding_calls, 1);
    assert_eq!(state.points, BTreeSet::from([ORPHAN.to_owned()]));
    assert!(state.mutations.is_empty(), "{:?}", state.mutations);
}

#[tokio::test]
async fn reindex_losing_its_lease_between_deletes_keeps_the_next_batch() {
    let report = reindex_with_loss_between_deletes(LeaseLoss::LocalRevocation).await;
    assert_eq!(report["success"], false, "{report}");
}

#[tokio::test]
async fn reindex_superseded_in_postgres_between_deletes_keeps_the_next_batch() {
    let report = reindex_with_loss_between_deletes(LeaseLoss::DatabaseSupersession).await;
    assert_eq!(report["success"], false, "{report}");
}

enum LeaseLoss {
    LocalRevocation,
    DatabaseSupersession,
}

async fn reindex_with_loss_between_deletes(loss: LeaseLoss) -> Value {
    const VECTOR_BATCH: usize = 500;
    let db = Arc::new(database().await);
    let vectors = Vectors::start(Arc::clone(&db), &[]).await;
    let (router, context) = fixture(&db, Some(&vectors)).await;
    let gate = Arc::new(VectorGate {
        entered: Semaphore::new(0),
        release: Semaphore::new(0),
    });
    let remaining = uuid::Uuid::from_u128(VECTOR_BATCH as u128 + 1).to_string();
    {
        let mut state = vectors.state.lock().expect("mock state");
        state.points = (1..=VECTOR_BATCH + 1)
            .map(|id| uuid::Uuid::from_u128(id as u128).to_string())
            .collect();
        state.scroll_page_size = Some(VECTOR_BATCH);
        state.first_delete_gate = Some(Arc::clone(&gate));
    }

    let run = tokio::spawn(async move { post(&router, "/api/memories/embeddings/reindex").await });
    gate.wait_for_entry().await;
    let pool = context.serve_pool().expect("fixture pool");
    match loss {
        LeaseLoss::LocalRevocation => pool.revoke_fence(),
        LeaseLoss::DatabaseSupersession => {
            let capture = pool.effective_capture();
            execute(&db, "UPDATE deployment_runtime SET fencing_epoch = 2").await;
            assert!(
                capture.is_current(),
                "the local lease still appears current"
            );
        }
    }
    gate.release.add_permits(1);

    let (status, body) = timeout(BUDGET, run)
        .await
        .expect("reindex finishes after lease loss")
        .expect("join reindex request");
    assert_eq!(status, StatusCode::OK, "{body:?}");
    let state = vectors.state.lock().expect("mock state");
    assert_eq!(state.mutations, ["delete"]);
    assert_eq!(state.points, BTreeSet::from([remaining]));
    body.expect("reindex failure report")
}

#[tokio::test]
async fn reindex_revoked_during_missing_collection_read_does_not_create() {
    let db = Arc::new(database().await);
    let vectors = Vectors::start(Arc::clone(&db), &[]).await;
    let (router, context) = fixture(&db, Some(&vectors)).await;
    let gate = Arc::new(VectorGate {
        entered: Semaphore::new(0),
        release: Semaphore::new(0),
    });
    {
        let mut state = vectors.state.lock().expect("mock state");
        state.collection_missing = true;
        state.collection_read_gate = Some(Arc::clone(&gate));
    }
    let run = tokio::spawn(async move { post(&router, "/api/memories/embeddings/reindex").await });
    gate.wait_for_entry().await;
    context.serve_pool().expect("fixture pool").revoke_fence();
    gate.release.add_permits(1);

    let (status, body) = timeout(BUDGET, run)
        .await
        .expect("reindex finishes after the schema read")
        .expect("join reindex request");
    assert_eq!(status, StatusCode::OK, "{body:?}");
    let state = vectors.state.lock().expect("mock state");
    assert_eq!(state.collection_requests, ["GET"]);
    assert!(state.collection_missing);
    assert!(state.mutations.is_empty(), "{:?}", state.mutations);
    let report = body.expect("reindex failure report");
    assert_eq!(report["success"], false, "{report}");
}

#[tokio::test]
async fn reindex_creates_once_and_verifies_the_schema_on_conflict() {
    let db = Arc::new(database().await);
    let vectors = Vectors::start(Arc::clone(&db), &[]).await;
    let (router, _) = fixture(&db, Some(&vectors)).await;
    for (missing, conflict, expected_requests) in [
        (false, false, &["GET"][..]),
        (true, false, &["GET", "PUT"][..]),
        (true, true, &["GET", "PUT", "GET"][..]),
    ] {
        {
            let mut state = vectors.state.lock().expect("mock state");
            state.collection_missing = missing;
            state.collection_conflict = conflict;
            state.collection_requests.clear();
        }
        let report = successful_report(&router, "/api/memories/embeddings/reindex").await;
        assert_eq!(report["success"], true, "{report}");
        let state = vectors.state.lock().expect("mock state");
        assert!(!state.collection_missing);
        assert_eq!(
            state.collection_requests.as_slice(),
            expected_requests,
            "missing={missing} conflict={conflict}"
        );
    }
}

#[tokio::test]
async fn stale_reconciliation_keeps_newer_repair_intent() {
    let db = Arc::new(database().await);
    execute(&db, SEED).await;
    execute(&db, "UPDATE memories SET vector_needs_reindex = true").await;
    let vectors = Vectors::start(Arc::clone(&db), &[LIVE]).await;
    let (configured, _) = fixture(&db, Some(&vectors)).await;
    vectors.state.lock().expect("mock state").during_embedding =
        Some("UPDATE memories SET rationale = 'New rationale from a concurrent writer'");
    let raced = successful_report(&configured, "/api/memories/reconcile").await;
    assert_eq!(raced["projection_intents"]["found"], 1);
    assert_eq!(raced["projection_intents"]["remaining"], 1);
    assert!(
        vectors
            .state
            .lock()
            .expect("mock state")
            .during_embedding
            .is_none(),
        "the rationale changed after the repair began"
    );
    assert!(
        has_repair_intent(&db).await,
        "a stale repair must retain the successor's intent"
    );
    let retried = successful_report(&configured, "/api/memories/reconcile").await;
    assert_eq!(retried["projection_intents"]["converged"], 1);
    assert_eq!(retried["projection_intents"]["remaining"], 0);
    assert!(
        !has_repair_intent(&db).await,
        "the successor repair converges"
    );
}

async fn has_repair_intent(db: &RunDatabase) -> bool {
    let url = db.url().to_owned();
    tokio::task::spawn_blocking(move || {
        connect_readwrite_without_grant(&url)
            .expect("query the private fixture database")
            .query_one(
                "SELECT vector_needs_reindex FROM memories WHERE id = $1::text::uuid",
                &[&LIVE],
            )
            .expect("read repair intent")
            .get(0)
    })
    .await
    .expect("join repair intent lookup")
}

#[tokio::test]
async fn crossrefs_and_invalidate_report_progress() {
    let db = Arc::new(database().await);
    let (router, context) = fixture(&db, None).await;
    let mut differences = Vec::new();
    compare(&router, CROSSREFS_EMPTY, &[], &mut differences).await;
    execute(&db, "INSERT INTO projects (id, name) VALUES ('3c8704a1-bf61-5f03-8578-ba9bfaa15eb3', 'Maintenance cross-reference corpus')").await;
    execute(&db, CROSSREFS_SEED).await;
    compare(&router, CROSSREFS, &[], &mut differences).await;
    execute(&db, "INSERT INTO projects (id, name) VALUES ('87067d4c-38e2-5760-ba7d-4977516907aa', 'Maintenance MCP corpus')").await;
    execute(&db, MCP_CROSSREFS_SEED).await;
    compare_mcp(&context, MCP_CROSSREFS, &[], &mut differences).await;
    assert!(
        differences.is_empty(),
        "Python cross-reference and invalidate parity:\n{}",
        differences.join("\n")
    );
    execute(&db, SEED).await;
    execute(
        &db,
        "
        INSERT INTO projects (id, name)
        VALUES ('773304b9-2156-4146-83c2-0479d99b5371', 'Maintenance second project');
        INSERT INTO memories (id, project_id, content)
        VALUES ('e277e834-545d-4f72-b566-c6c8381a723e', '773304b9-2156-4146-83c2-0479d99b5371',
                'A second project memory');
    ",
    )
    .await;
    let vectors = Vectors::start(Arc::clone(&db), &[LIVE]).await;
    let (router, _) = fixture(&db, Some(&vectors)).await;
    let gate = Arc::new(VectorGate {
        entered: Semaphore::new(0),
        release: Semaphore::new(0),
    });
    vectors.state.lock().expect("mock state").gate = Some(Arc::clone(&gate));
    let first = format!("/api/memories/invalidate?project_id={PROJECT}");
    assert_eq!(
        successful_report(&router, &first).await["vectors_cleared"],
        true
    );
    gate.wait_for_entry().await;
    let (status, before) = request(&router, Method::GET, JOB_STATUS).await;
    assert_eq!(status, StatusCode::OK);
    let before = before.expect("idle invalidate must be tracked");
    assert_eq!(before["status"], "running");
    assert!(before["job_id"].is_string());

    let second = format!("/api/memories/invalidate?project_id={SECOND_PROJECT}");
    let occupied = successful_report(&router, &second).await;
    let python: Value = serde_json::from_str(INVALIDATE).expect("recorded Python invalidate");
    let mut expected = python["response"]["body"].clone();
    // There is no graph backend in this fixture.
    expected
        .as_object_mut()
        .expect("clear report")
        .remove("graph_cleared");
    assert_eq!(occupied, expected);
    gate.wait_for_entry().await;
    let (status, during) = request(&router, Method::GET, JOB_STATUS).await;
    assert_eq!(status, StatusCode::OK);
    let during = during.expect("occupied job snapshot");
    assert_eq!(
        during, before,
        "occupied invalidate must keep the active snapshot"
    );
    {
        let mut state = vectors.state.lock().expect("mock state");
        assert_eq!(
            state
                .mutations
                .iter()
                .filter(|event| **event == "clear")
                .count(),
            2
        );
        state.gate = None;
    }
    gate.release.add_permits(2);
    timeout(BUDGET, async {
        let mut poll = tokio::time::interval(Duration::from_millis(10));
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            poll.tick().await;
            let (status, snapshot) = request(&router, Method::GET, JOB_STATUS).await;
            assert_eq!(status, StatusCode::OK);
            let snapshot = snapshot.expect("tracked job snapshot");
            assert_eq!(snapshot["job_id"], before["job_id"]);
            if snapshot["status"] == "completed" || snapshot["status"] == "failed" {
                break;
            }
        }
    })
    .await
    .expect("terminal rebuild releases the job slot");
}

#[tokio::test]
async fn absent_project_clears_nothing_and_a_deleted_one_is_refused() {
    let db = Arc::new(database().await);
    let vectors = Vectors::start(Arc::clone(&db), &[LIVE]).await;
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind graph fixture");
    let port = listener.local_addr().expect("graph fixture address").port();
    let graph_calls = Arc::new(AtomicUsize::new(0));
    let accepted = Arc::clone(&graph_calls);
    let graph = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            accepted.fetch_add(1, Ordering::SeqCst);
            drop(socket);
        }
    });
    let (router, _) = fixture_with_graph(&db, Some(&vectors), Some(port)).await;

    // The empty rebuild needs no prompts and leaves a finished job to compare below.
    let mut differences = Vec::new();
    compare(&router, GRAPH_REBUILD_INVALID, &[], &mut differences).await;
    compare(&router, GRAPH_REBUILD_EMPTY, &[], &mut differences).await;

    execute(&db, SEED).await;
    execute(
        &db,
        "
        INSERT INTO projects (id, name)
        VALUES ('773304b9-2156-4146-83c2-0479d99b5371', 'Maintenance second project');
        INSERT INTO memories (id, project_id, content, is_global)
        VALUES ('e277e834-545d-4f72-b566-c6c8381a723e', '773304b9-2156-4146-83c2-0479d99b5371',
                'A global memory of the second project', true);
        INSERT INTO memory_crossrefs (source_id, target_id, similarity)
        VALUES ('9d28e546-58b4-4d6c-a6f9-7233cbb297a2', 'e277e834-545d-4f72-b566-c6c8381a723e', 0.5);
    ",
    )
    .await;
    let rows = stored_memories(&db).await;
    assert!(rows.contains(LIVE) && rows.contains("similarity"), "{rows}");
    let job = request(&router, Method::GET, JOB_STATUS).await;
    assert_eq!(job.1.as_ref().expect("finished job")["status"], "completed");

    compare(&router, INVALIDATE_ABSENT, &[], &mut differences).await;
    compare(&router, GRAPH_CLEAR_ABSENT, &[], &mut differences).await;
    assert!(differences.is_empty(), "{}", differences.join("\n"));

    execute(
        &db,
        "UPDATE projects SET deleted_at = now() WHERE id = '773304b9-2156-4146-83c2-0479d99b5371'",
    )
    .await;
    let invalidate = format!("/api/memories/invalidate?project_id={SECOND_PROJECT}");
    let refusal = format!("Project {SECOND_PROJECT} is absent or deleted");
    assert_eq!(
        post(&router, &invalidate).await,
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Some(json!({"detail": refusal}))
        )
    );
    let clear = format!("/api/memories/graph/clear?project_id={SECOND_PROJECT}");
    assert_eq!(
        post(&router, &clear).await,
        (
            StatusCode::NOT_FOUND,
            Some(json!({"detail": "Project not found"}))
        )
    );

    assert_eq!(stored_memories(&db).await, rows);
    assert_eq!(request(&router, Method::GET, JOB_STATUS).await, job);
    assert_eq!(graph_calls.load(Ordering::SeqCst), 0);
    {
        let state = vectors.state.lock().expect("mock state");
        assert!(state.mutations.is_empty(), "{:?}", state.mutations);
        assert_eq!(state.embedding_calls, 0);
        assert!(state.points.contains(LIVE));
    }
    graph.abort();
}

/// Every memory and cross-reference row, as text.
async fn stored_memories(db: &RunDatabase) -> String {
    let url = db.url().to_owned();
    tokio::task::spawn_blocking(move || {
        connect_readwrite_without_grant(&url)
            .expect("query the private fixture database")
            .query_one(
                "SELECT concat((SELECT json_agg(m ORDER BY m.id) FROM memories m),
                               (SELECT json_agg(c) FROM memory_crossrefs c))",
                &[],
            )
            .expect("read stored memories")
            .get(0)
    })
    .await
    .expect("join stored memory lookup")
}

#[tokio::test]
async fn invalidate_requeue_failure_restores_previous_job() {
    let db = Arc::new(database().await);
    let vectors = Vectors::start(Arc::clone(&db), &[]).await;
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind graph fixture");
    let port = listener.local_addr().expect("graph fixture address").port();
    let graph = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            drop(socket);
        }
    });
    let (router, _) = fixture_with_graph(&db, Some(&vectors), Some(port)).await;
    let path = "/api/memories/invalidate";
    let report = successful_report(&router, path).await;
    assert!(report.get("graph_cleared").is_none());
    assert_eq!(report["graph_error"], "Graph clear failed");
    let previous = timeout(BUDGET, async {
        let mut poll = tokio::time::interval(Duration::from_millis(10));
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            poll.tick().await;
            let (status, snapshot) = request(&router, Method::GET, JOB_STATUS).await;
            assert_eq!(status, StatusCode::OK);
            let snapshot = snapshot.expect("tracked rebuild snapshot");
            if snapshot["status"] != "running" {
                break snapshot;
            }
        }
    })
    .await
    .expect("previous rebuild reaches a terminal state");
    assert_eq!(previous["status"], "completed");
    let prior_mutations = vectors.state.lock().expect("mock state").mutations.len();

    execute(
        &db,
        "
        CREATE FUNCTION reject_graph_requeue() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN RAISE EXCEPTION 'fixture requeue failure'; END; $$;
        CREATE TRIGGER reject_graph_requeue BEFORE UPDATE OF graph_processed ON memories
        FOR EACH STATEMENT EXECUTE FUNCTION reject_graph_requeue();
    ",
    )
    .await;
    let (status, body) = post(&router, path).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body, Some(json!({"detail": "Memory index clear failed"})));
    let (status, snapshot) = request(&router, Method::GET, JOB_STATUS).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(snapshot, Some(previous));
    assert_eq!(
        vectors.state.lock().expect("mock state").mutations.len(),
        prior_mutations
    );
    graph.abort();
}

#[tokio::test]
async fn authenticated_scroll_refuses_redirects() {
    let db = Arc::new(database().await);
    let vectors = Vectors::start(Arc::clone(&db), &[]).await;
    vectors.state.lock().expect("mock state").redirect_scroll = true;
    let (router, _) = fixture(&db, Some(&vectors)).await;

    let report = successful_report(&router, "/api/memories/reconcile?dry_run=true").await;
    let state = vectors.state.lock().expect("mock state");
    assert_eq!(state.authenticated_scrolls, 1);
    assert_eq!(state.scrolls.len(), 1);
    assert_eq!(report["qdrant"]["error"], "Vector reconciliation failed");
    assert_eq!(report["qdrant"]["errors"], 1);
}
