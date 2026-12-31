mod managed_refill;
mod tool_fill;
mod tool_writer;

use std::{
    collections::BTreeMap,
    path::Path as FsPath,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use axum::{
    Json, Router,
    extract::{Path, Request, State},
    http::{StatusCode, header::AUTHORIZATION},
    middleware::{Next, from_fn_with_state},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use gobby_core::{
    bootstrap::RouteBackend,
    deployment::deployment_token,
    embedding_generation::{
        EmbeddingGenerationError, EmbeddingGenerationSnapshot, EmbeddingServingSlot,
        ProjectionSourceKind, SwitchJournal, SwitchPhase,
    },
    family::{
        ConfigEpoch, ConfigEpochPublisher, ContextParts, Extensions, FamilyContext, config_channel,
    },
    mcp::{ToolContext, ToolDefinition, ToolError, ToolFamily, ToolRegistry, ToolServer},
    postgres_pool::Pool,
};
use gobby_runtime::{
    active_credentials::ActiveCredentials, embedding_switch::EmbeddingSwitchJournal,
    secrets::SecretStore,
};
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::Notify};
use uuid::Uuid;

use super::{
    AdmissionDeps, FAMILY_STOP_BUDGET, Registry, RunnerMode, ServingConsumer, ServingRegistration,
    arm_fence, await_serving, periodic, with_hub,
};
use crate::{
    front_door::registry::activation_plan,
    mcp::{
        caller_sessions::HubCallerSessions, intercept::NativeTools, registry_hook::NativeToolsSlot,
        routing::BackendTable,
    },
    serve::install_mcp_runtime,
};

const MEMORY_COLLECTION: &str = "memories";
const TOOL_COLLECTION: &str = "tool_embeddings";
const STAGED_TOOLS: &str = "tool_embeddings@switch-fixture";
const NATIVE_SERVER: &str = "fixture-native-catalog";
const NATIVE_TOOL: &str = "fixture_native_lookup";
const EXTERNAL_TOOL: &str = "fixture_external_lookup";
const MODEL: &str = "fixture-joint-embedding";
const REVISION: i64 = 19;
pub(super) const EMBEDDING_KEY: &str = "ai.embeddings.api_key";
pub(super) const QDRANT_KEY: &str = "databases.qdrant.api_key";
const SECRET_NAME: &str = "FIXTURE_SERVING_TOKEN";
pub(super) const SECRET_REFERENCE: &str = "$secret:FIXTURE_SERVING_TOKEN";
pub(super) const PUBLISHED_KEY: &str = "fixture-published-key";

struct Catalog;

impl ToolFamily for Catalog {
    fn server(&self) -> ToolServer {
        ToolServer::new(
            NATIVE_SERVER,
            "Fixture catalog",
            vec![ToolDefinition::from_input_schema(
                NATIVE_TOOL,
                "Find an item in the native catalog",
                json!({"type": "object"}),
                fixture_tool,
            )],
        )
    }
}

async fn fixture_tool(_: ToolContext, _: Value) -> Result<Value, ToolError> {
    panic!("embedding catalog metadata must not call the tool")
}

#[derive(Clone, Copy)]
enum Scenario {
    DefaultProxy,
    Success,
    ToolWriteFails,
    CaptureChanges,
    JournalAppears,
    BareAlias,
}

type Points = BTreeMap<String, BTreeMap<String, Value>>;

struct VectorFixture {
    scenario: Scenario,
    pool: Arc<Pool>,
    config: Arc<ConfigEpochPublisher>,
    tool_attempt: Notify,
    guard_checkpoint: Notify,
    fail_embedding: AtomicBool,
    writes: AtomicUsize,
    raw_tombstone: String,
    tombstone_received: Notify,
    finish_tombstone: Notify,
    points: Mutex<Points>,
}

impl VectorFixture {
    fn new(
        scenario: Scenario,
        pool: Arc<Pool>,
        config: Arc<ConfigEpochPublisher>,
        raw_tombstone: String,
        points: Points,
    ) -> Self {
        Self {
            scenario,
            pool,
            config,
            tool_attempt: Notify::new(),
            guard_checkpoint: Notify::new(),
            fail_embedding: AtomicBool::new(false),
            writes: AtomicUsize::new(0),
            raw_tombstone,
            tombstone_received: Notify::new(),
            finish_tombstone: Notify::new(),
            points: Mutex::new(points),
        }
    }
}

async fn embeddings(
    State(fixture): State<Arc<VectorFixture>>,
    Json(body): Json<Value>,
) -> Response {
    if fixture.fail_embedding.load(Ordering::Relaxed) {
        return StatusCode::BAD_GATEWAY.into_response();
    }
    embedding_answer(&body)
}

/// One fixed embedding for each input.
fn embedding_answer(body: &Value) -> Response {
    let count = body["input"].as_array().map_or(1, Vec::len);
    let data: Vec<_> = (0..count)
        .map(|index| json!({"index": index, "embedding": [1.0, 0.0, 0.0]}))
        .collect();
    Json(json!({"data": data})).into_response()
}

async fn require_published_credentials(
    State(fixture): State<Arc<VectorFixture>>,
    request: Request,
    next: Next,
) -> Response {
    if matches!(fixture.scenario, Scenario::Success) {
        let has_published_key = if request.uri().path() == "/v1/embeddings" {
            request.headers().get(AUTHORIZATION).is_some_and(|key| {
                key.to_str()
                    .ok()
                    .and_then(|key| key.strip_prefix("Bearer "))
                    == Some(PUBLISHED_KEY)
            })
        } else {
            request
                .headers()
                .get("api-key")
                .is_some_and(|key| key == PUBLISHED_KEY)
        };
        if !has_published_key {
            return StatusCode::UNAUTHORIZED.into_response();
        }
    }
    next.run(request).await
}

async fn aliases(State(fixture): State<Arc<VectorFixture>>) -> Json<Value> {
    let aliases = if matches!(fixture.scenario, Scenario::BareAlias) {
        fixture.guard_checkpoint.notify_one();
        json!([{"alias_name": MEMORY_COLLECTION, "collection_name": "memories@fixture"}])
    } else {
        json!([])
    };
    Json(json!({"status": "ok", "result": {"aliases": aliases}}))
}

async fn write_points(
    Path(collection): Path<String>,
    State(fixture): State<Arc<VectorFixture>>,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let previous_writes = fixture.writes.fetch_add(1, Ordering::Relaxed);
    if matches!(fixture.scenario, Scenario::JournalAppears) && previous_writes == 0 {
        let journal = json!({
            "run_id": Uuid::new_v4(),
            "catalog_key": "fixture-next-catalog",
            "target_dim": 3,
            "target_model": "fixture-next-model",
            "target_query_prefix": null,
            "target_api_base": null,
            "provider": "fixture",
            "phase": "staging",
            "started_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
        });
        // Leave the embedding revision fixed so this exercises the journal check.
        fixture
            .pool
            .get()
            .await
            .unwrap()
            .execute(
                "INSERT INTO config_store (key, value, revision)
                 VALUES ('ai.embeddings.switch_run', $1, $2)",
                &[&journal.to_string(), &REVISION],
            )
            .await
            .unwrap();
        fixture.guard_checkpoint.notify_one();
    }
    if collection == TOOL_COLLECTION {
        if matches!(fixture.scenario, Scenario::ToolWriteFails) {
            fixture.tool_attempt.notify_one();
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"status": "fixture rejected tool upsert"})),
            );
        }
        if matches!(fixture.scenario, Scenario::CaptureChanges) {
            let revision: i64 = fixture
                .pool
                .get()
                .await
                .unwrap()
                .query_one(
                    "UPDATE config_state SET revision = revision + 1 WHERE id IS TRUE RETURNING revision",
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            fixture
                .config
                .reload(|| async {
                    Ok::<_, std::convert::Infallible>(ConfigEpoch {
                        revision,
                        active_values: fixture.config.current().active_values,
                    })
                })
                .await
                .unwrap();
        }
        fixture.tool_attempt.notify_one();
    }
    let mut points = fixture.points.lock().unwrap();
    let collection = points.entry(collection).or_default();
    for point in body["points"].as_array().expect("fixture point batch") {
        collection.insert(point["id"].as_str().unwrap().to_owned(), point.clone());
    }
    (StatusCode::OK, qdrant_ok())
}

async fn delete_points(
    Path(collection): Path<String>,
    State(fixture): State<Arc<VectorFixture>>,
    Json(body): Json<Value>,
) -> Json<Value> {
    fixture.writes.fetch_add(1, Ordering::Relaxed);
    if matches!(fixture.scenario, Scenario::Success)
        && collection == TOOL_COLLECTION
        && body["points"] == json!([fixture.raw_tombstone])
    {
        fixture.tombstone_received.notify_one();
        fixture.finish_tombstone.notified().await;
    }
    let mut points = fixture.points.lock().unwrap();
    let collection = points.entry(collection).or_default();
    if let Some(ids) = body["points"].as_array() {
        for id in ids {
            collection.remove(id.as_str().unwrap());
        }
    }
    if let Some(conditions) = body["filter"]["must"].as_array() {
        for condition in conditions {
            if condition["key"] == "source_id" {
                collection.retain(|_, point| {
                    point["payload"]["source_id"] != condition["match"]["value"]
                });
            }
        }
    }
    qdrant_ok()
}

fn qdrant_ok() -> Json<Value> {
    Json(json!({"status": "ok", "result": {"status": "completed"}}))
}

pub(super) struct Rows {
    pub(super) memory: Uuid,
    deleted_memory: Uuid,
    project: Uuid,
    pub(super) server: Uuid,
    pub(super) tool: Uuid,
    deleted_tool: Uuid,
}

impl Rows {
    pub(super) async fn seed(pool: &Pool, values: &Value) -> (Self, i64) {
        let rows = Self {
            memory: Uuid::new_v4(),
            deleted_memory: Uuid::new_v4(),
            project: Uuid::new_v4(),
            server: Uuid::new_v4(),
            tool: Uuid::new_v4(),
            deleted_tool: Uuid::new_v4(),
        };
        let connection = pool.get().await.unwrap();
        connection
            .execute(
                "UPDATE config_state SET revision = $1 WHERE id IS TRUE",
                &[&REVISION],
            )
            .await
            .unwrap();
        for (key, value) in values.as_object().unwrap() {
            connection
                .execute(
                    "INSERT INTO config_store (key, value, revision) VALUES ($1, $2, $3)
                     ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, revision = EXCLUDED.revision",
                    &[&key, &value.to_string(), &REVISION],
                )
                .await
                .unwrap();
        }
        connection
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1, 'vector-fixture')",
                &[&rows.project],
            )
            .await
            .unwrap();
        connection
            .execute(
                "INSERT INTO memories (id, project_id, content, memory_type, source_type)
                 VALUES ($1, $2, 'joint serving memory fixture', 'fact', 'manual')",
                &[&rows.memory, &rows.project],
            )
            .await
            .unwrap();
        connection
            .execute(
                "INSERT INTO mcp_servers (id, project_id, name, transport, command)
                 VALUES ($1, $2, 'fixture-external-cache', 'stdio', 'unused-fixture-command')",
                &[&rows.server, &rows.project],
            )
            .await
            .unwrap();
        connection
            .execute(
                "INSERT INTO tools (id, mcp_server_id, name, description, input_schema)
                 VALUES ($1, $2, $3, 'Find an item in the external cache', '{\"type\": \"object\"}')",
                &[&rows.tool, &rows.server, &EXTERNAL_TOOL],
            )
            .await
            .unwrap();
        let ledger = connection
            .query_one(
                "WITH fixture_changes AS (
                     INSERT INTO embedding_projection_changes (source_kind, source_id, is_tombstone)
                     VALUES ('memory', $1, false), ('tool', $2, false), ('memory', $3, true), ('tool', $4, true)
                     RETURNING sequence, source_kind
                 ) SELECT max(sequence), count(DISTINCT source_kind) FROM fixture_changes",
                &[
                    &rows.memory.to_string(),
                    &rows.tool.to_string(),
                    &rows.deleted_memory.to_string(),
                    &rows.deleted_tool.to_string(),
                ],
            )
            .await
            .unwrap();
        assert_eq!(
            ledger.get::<_, i64>(1),
            2,
            "the fixture must require separate writes to both collections"
        );
        (rows, ledger.get(0))
    }
}

async fn acknowledgements(pool: &Pool, id: Uuid) -> Vec<(String, i64, bool)> {
    pool.get()
        .await
        .unwrap()
        .query(
            "SELECT generation, committed_revision, acknowledged
             FROM embedding_generation_acks WHERE daemon_instance_id = $1",
            &[&id],
        )
        .await
        .unwrap()
        .into_iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect()
}

fn switch_journal(phase: SwitchPhase, model: &str, dim: u32) -> SwitchJournal {
    SwitchJournal {
        run_id: Uuid::new_v4().to_string(),
        catalog_key: "fixture-next-catalog".into(),
        target_dim: dim,
        target_model: model.into(),
        target_query_prefix: None,
        target_api_base: None,
        provider: "fixture".into(),
        phase,
        started_at: "2026-01-01T00:00:00Z".into(),
        updated_at: "2026-01-01T00:00:00Z".into(),
        old_catalog_id: None,
        old_dim: Some(3),
        old_physical_names: Default::default(),
        physical_names: [(TOOL_COLLECTION.into(), STAGED_TOOLS.into())].into(),
        caught_up_watermark: 0,
        error: None,
    }
}

/// Store or remove the switch journal the way a switch does, which raises the
/// global configuration revision.
async fn store_switch_journal(pool: &Arc<Pool>, journal: Option<&SwitchJournal>) -> i64 {
    let snapshot = EmbeddingGenerationSnapshot::read(pool).await.unwrap();
    let current = snapshot
        .rows
        .iter()
        .find(|row| row.key == "ai.embeddings.switch_run")
        .and_then(|row| row.value["run_id"].as_str());
    let home = tempfile::tempdir().unwrap();
    let secrets = SecretStore::new(Arc::clone(pool), home.path().to_path_buf());
    let revision = EmbeddingSwitchJournal::new(pool, &secrets)
        .compare_and_set_switch_journal(snapshot.revision, current, journal)
        .await
        .expect("store the switch journal");
    assert!(revision > snapshot.revision);
    revision
}

async fn write_config(pool: &Pool, key: &str, value: Value) -> i64 {
    pool.get()
        .await
        .unwrap()
        .query_one(
            "WITH next AS (
                 UPDATE config_state SET revision = revision + 1 WHERE id IS TRUE RETURNING revision
             )
             INSERT INTO config_store (key, value, revision) SELECT $1, $2, revision FROM next
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, revision = EXCLUDED.revision
             RETURNING revision",
            &[&key, &value.to_string()],
        )
        .await
        .unwrap()
        .get(0)
}

pub(super) fn point_id(server: &str, tool: &str) -> String {
    Uuid::new_v5(&Uuid::NAMESPACE_DNS, format!("{server}/{tool}").as_bytes()).to_string()
}

pub(super) async fn publish_credentials(pool: &Arc<Pool>, home: &FsPath, values: &Value) -> String {
    let token = deployment_token(home);
    let store = SecretStore::new(Arc::clone(pool), home.to_path_buf());
    store
        .set_in(SECRET_NAME, PUBLISHED_KEY, "general", None, None)
        .await
        .unwrap();
    let mut bindings = serde_json::Map::new();
    for key in [EMBEDDING_KEY, QDRANT_KEY] {
        let aad = format!("config-binding:{token}:{key}:fixture-fingerprint");
        let sealed = store
            .seal(PUBLISHED_KEY.as_bytes(), aad.as_bytes())
            .await
            .unwrap();
        bindings.insert(
            key.to_owned(),
            json!({
                "reference": SECRET_REFERENCE,
                "fingerprint": "fixture-fingerprint",
                "sealed": sealed,
            }),
        );
    }
    let state = json!({
        "desired_values": {},
        "active_values": values,
        "desired_overrides": {},
        "pending_restart_keys": [],
        "failed_live_keys": {},
        "desired_bindings": {},
        "active_bindings": bindings,
    });
    pool.get()
        .await
        .unwrap()
        .execute(
            "INSERT INTO config_active_state (deployment_token, revision, state, published_at)
             VALUES ($1, $2, $3, now())",
            &[&token, &REVISION, &state],
        )
        .await
        .unwrap();
    store
        .set_in(SECRET_NAME, "fixture-rotated-key", "general", None, None)
        .await
        .unwrap();
    token
}

async fn cold_start(pool: Arc<Pool>, id: Uuid, scenario: Scenario) -> Vec<(String, i64, bool)> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mut values = json!({
        "ai.embeddings.api_base": format!("{base}/v1"),
        "ai.embeddings.model": MODEL,
        "ai.embeddings.dim": 3,
        "databases.qdrant.url": base,
        "databases.falkordb.graph_search": false,
    });
    let home = tempfile::tempdir().unwrap();
    let mut extensions = Extensions::new();
    let credential_token = if matches!(scenario, Scenario::Success) {
        values[EMBEDDING_KEY] = json!(SECRET_REFERENCE);
        values[QDRANT_KEY] = json!(SECRET_REFERENCE);
        extensions.insert(ActiveCredentials::new(Arc::clone(&pool), home.path()));
        Some(publish_credentials(&pool, home.path(), &values).await)
    } else {
        None
    };
    let (rows, watermark) = Rows::seed(&pool, &values).await;
    let (config_publisher, config) = config_channel(ConfigEpoch {
        revision: REVISION,
        active_values: Arc::new(values.as_object().unwrap().clone()),
    });
    let stale_tool = point_id(&rows.server.to_string(), "deleted_tool");
    let fixture = Arc::new(VectorFixture::new(
        scenario,
        Arc::clone(&pool),
        Arc::clone(&config_publisher),
        rows.deleted_tool.to_string(),
        BTreeMap::from([
            (
                MEMORY_COLLECTION.to_owned(),
                BTreeMap::from([(
                    rows.deleted_memory.to_string(),
                    json!({"id": rows.deleted_memory}),
                )]),
            ),
            (
                TOOL_COLLECTION.to_owned(),
                BTreeMap::from([
                    (
                        stale_tool.clone(),
                        json!({"id": stale_tool, "payload": {"source_id": rows.deleted_tool}}),
                    ),
                    (
                        rows.deleted_tool.to_string(),
                        json!({"id": rows.deleted_tool}),
                    ),
                ]),
            ),
        ]),
    ));
    let app = vector_app(&fixture);
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let fence = arm_fence(&pool, 1).await;
    extensions.insert(NativeToolsSlot::default());
    extensions.insert(NativeTools::new(
        ToolRegistry::new(vec![Box::new(Catalog)]).unwrap(),
        BackendTable::new([], None).unwrap(),
        Arc::new(HubCallerSessions::new(Arc::clone(&pool))),
    ));
    let routes = if matches!(scenario, Scenario::DefaultProxy) {
        BTreeMap::new()
    } else {
        BTreeMap::from([("memory".to_owned(), RouteBackend::Native)])
    };
    let activation = activation_plan(&[&gobby_memory::MEMORY], &routes);
    let context = FamilyContext::new(
        install_mcp_runtime(
            ContextParts {
                publisher: FamilyContext::unconfigured().publisher(),
                backend: None,
                lease: None,
                budget: None,
                serve_pool: Some(Arc::clone(&pool)),
                config,
                home: home.path().to_path_buf(),
                degraded: Default::default(),
                config_publisher,
                startup: None,
                extensions,
            },
            &activation,
        )
        .await
        .expect("memory runtime installation"),
    );
    let consumer = context.extension::<ServingConsumer>();
    let slot = context.extension::<EmbeddingServingSlot>();
    if matches!(scenario, Scenario::DefaultProxy) {
        server.abort();
        assert_eq!(activation[0].backend, RouteBackend::Proxy);
        assert!(
            consumer.is_none(),
            "default memory must preserve Python ownership"
        );
        assert!(
            slot.is_none(),
            "default memory must not install a native serving slot"
        );
        assert_eq!(fixture.writes.load(Ordering::Relaxed), 0);
        return acknowledgements(&pool, id).await;
    }
    assert!(slot.as_ref().and_then(|slot| slot.current()).is_none());
    assert!(acknowledgements(&pool, id).await.is_empty());
    let registry = Arc::new(Registry::new(vec![ServingRegistration::group()]));
    if let Some(consumer) = &consumer {
        ServingRegistration::new(Arc::clone(&pool), Arc::clone(consumer), id)
            .bind(&registry, &fence)
            .unwrap();
    }
    let driver = periodic::start(RunnerMode::Rust, registry, AdmissionDeps { hub: true })
        .expect("start R4 for the composed daemon");

    let guard_case = matches!(scenario, Scenario::JournalAppears | Scenario::BareAlias);
    let checkpoint = if guard_case {
        &fixture.guard_checkpoint
    } else {
        &fixture.tool_attempt
    };
    let attempted = tokio::time::timeout(FAMILY_STOP_BUDGET, checkpoint.notified()).await;
    if attempted.is_err() {
        driver.lease_lost().await;
        server.abort();
        assert!(!guard_case, "cold R4 serving must reach the guard fixture");
        panic!("cold R4 serving must attempt to write the tool collection");
    }
    let consumer = consumer.expect("cold composition must install its own serving consumer");
    if matches!(scenario, Scenario::Success) {
        let tombstone =
            tokio::time::timeout(FAMILY_STOP_BUDGET, fixture.tombstone_received.notified()).await;
        let early_slot = slot.as_ref().and_then(|slot| slot.current());
        let early_acks = acknowledgements(&pool, id).await;
        fixture.finish_tombstone.notify_one();
        let serving = await_serving(|| consumer.current()).await;
        let observed = slot.and_then(|slot| slot.current());
        let acks = acknowledgements(&pool, id).await;
        let writes = fixture.writes.load(Ordering::Relaxed);
        pool.get()
            .await
            .unwrap()
            .execute(
                "UPDATE config_active_state SET state = state #- ARRAY['active_bindings', $2]
                 WHERE deployment_token = $1",
                &[
                    &credential_token.expect("published serving credentials"),
                    &EMBEDDING_KEY,
                ],
            )
            .await
            .unwrap();
        let missing_binding = tokio::time::timeout(FAMILY_STOP_BUDGET, consumer.retarget()).await;
        driver.lease_lost().await;
        server.abort();
        tombstone.expect("the captured bound includes the raw tool UUID tombstone");
        assert!(
            early_slot.is_none(),
            "tool replay still has an outstanding write"
        );
        assert!(
            early_acks.is_empty(),
            "tool replay still has an outstanding write"
        );
        let serving = serving.expect("both projections must publish one serving generation");
        assert!(Arc::ptr_eq(
            &serving,
            &observed.expect("composed serving slot")
        ));
        assert_eq!(serving.binding.config.model, MODEL);
        assert_eq!(serving.binding.revision, REVISION);
        assert_eq!(serving.binding.caught_up_watermark, watermark);
        assert_eq!(
            serving
                .binding
                .collection(ProjectionSourceKind::Memory, MEMORY_COLLECTION)
                .unwrap(),
            MEMORY_COLLECTION
        );
        assert_eq!(
            serving
                .binding
                .collection(ProjectionSourceKind::Tool, TOOL_COLLECTION)
                .unwrap(),
            TOOL_COLLECTION
        );
        assert_eq!(
            acks.first(),
            Some(&(serving.binding.generation.clone(), REVISION, true))
        );
        assert!(matches!(
            missing_binding,
            Ok(Err(EmbeddingGenerationError::Unavailable))
        ));
        assert_eq!(fixture.writes.load(Ordering::Relaxed), writes);

        let points = fixture.points.lock().unwrap();
        assert_eq!(
            points[MEMORY_COLLECTION].len(),
            1,
            "memory tombstone must replay"
        );
        assert_eq!(
            points[MEMORY_COLLECTION][&rows.memory.to_string()]["vector"],
            json!([1.0, 0.0, 0.0])
        );
        let tools = &points[TOOL_COLLECTION];
        let external = &tools[&point_id(&rows.server.to_string(), EXTERNAL_TOOL)];
        assert_eq!(external["payload"]["source_id"], json!(rows.tool));
        assert_eq!(external["payload"]["project_id"], json!(rows.project));
        assert_eq!(external["vector"], json!([1.0, 0.0, 0.0]));
        let internal = &tools[&point_id(NATIVE_SERVER, NATIVE_TOOL)];
        assert_eq!(internal["payload"]["server_id"], NATIVE_SERVER);
        assert_eq!(internal["payload"]["tool_name"], NATIVE_TOOL);
        assert!(
            !tools.contains_key(&stale_tool),
            "tombstone must remove the point by source ID"
        );
        assert!(
            !tools.contains_key(&rows.deleted_tool.to_string()),
            "tombstone must remove the legacy raw UUID"
        );
        acks
    } else {
        // Retarget takes the same transition lock as R4, so the first attempt has
        // resolved before we inspect the slot and acknowledgement. Keep the
        // fault active for the additional attempt.
        let retarget = tokio::time::timeout(FAMILY_STOP_BUDGET, consumer.retarget()).await;
        let observed = slot.and_then(|slot| slot.current());
        let acks = acknowledgements(&pool, id).await;
        driver.lease_lost().await;
        server.abort();
        if guard_case {
            let allowed_writes = usize::from(matches!(scenario, Scenario::JournalAppears));
            assert_eq!(
                fixture.writes.load(Ordering::Relaxed),
                allowed_writes,
                "a conflicted legacy fill must stop before its next Qdrant write"
            );
        }
        assert!(retarget.expect("failed retarget must resolve").is_err());
        assert!(
            observed.is_none(),
            "a failed joint projection must not publish a slot"
        );
        if matches!(scenario, Scenario::CaptureChanges) {
            assert!(fixture.config.current().revision > REVISION);
        }
        acks
    }
}

fn vector_app(fixture: &Arc<VectorFixture>) -> Router {
    Router::new()
        .route("/v1/embeddings", post(embeddings))
        .route("/aliases", get(aliases))
        .route(
            "/collections/{collection}",
            get(|| async {
                Json(json!({"status": "ok", "result": {"config": {"params": {
                    "vectors": {"size": 3, "distance": "Cosine"}
                }}}}))
            })
            .put(|State(fixture): State<Arc<VectorFixture>>| async move {
                fixture.writes.fetch_add(1, Ordering::Relaxed);
                qdrant_ok()
            }),
        )
        .route("/collections/{collection}/points", put(write_points))
        .route(
            "/collections/{collection}/points/delete",
            post(delete_points),
        )
        .layer(from_fn_with_state(
            Arc::clone(fixture),
            require_published_credentials,
        ))
        .with_state(Arc::clone(fixture))
}

#[test]
fn cold_r4_leaves_default_proxy_memory_dormant() {
    with_hub(async |pool, id| {
        let acks = cold_start(pool, id, Scenario::DefaultProxy).await;
        assert!(acks.is_empty());
    });
}

#[test]
fn cold_r4_fills_and_replays_memory_and_tools_before_acknowledging() {
    with_hub(async |pool, id| {
        let acks = cold_start(pool, id, Scenario::Success).await;
        assert_eq!(acks.len(), 1, "both collections share one acknowledgement");
    });
}

#[test]
fn cold_r4_withholds_slot_and_ack_when_tool_write_fails() {
    with_hub(async |pool, id| {
        let acks = cold_start(pool, id, Scenario::ToolWriteFails).await;
        assert!(acks.is_empty());
    });
}

#[test]
fn cold_r4_withholds_slot_and_ack_when_capture_changes() {
    with_hub(async |pool, id| {
        let acks = cold_start(pool, id, Scenario::CaptureChanges).await;
        assert!(acks.is_empty());
    });
}

#[test]
fn cold_r4_stops_legacy_writes_on_switch_journal_or_alias() {
    with_hub(async |pool, id| {
        let acks = cold_start(pool, id, Scenario::JournalAppears).await;
        assert!(acks.is_empty());
    });
    with_hub(async |pool, id| {
        let acks = cold_start(pool, id, Scenario::BareAlias).await;
        assert!(acks.is_empty());
    });
}
