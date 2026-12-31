use std::{
    collections::BTreeMap,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{Request as AxumRequest, State},
    http::{Method, Request, StatusCode},
};
use gobby_ai::switch::{
    SwitchRouteInputs,
    coordinator::{EmbeddingSwitchCoordinator, SwitchRun, SwitchRunInput, SwitchRunner},
};
use gobby_core::{
    api_key_format,
    bootstrap::RouteBackend,
    embedding_generation::{EmbeddingGenerationState, EmbeddingServingSlot, ProjectionSourceKind},
    family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, StartForm, config_channel},
    mcp::ToolRegistry,
    postgres_pool::{Pool, TransactionError},
};
use gobby_runtime::{
    active_credentials::ActiveCredentials,
    config::active_state,
    config_write::{self, ConfigWrite},
    json::Json as ConfigJson,
    secrets::SecretStore,
    validation::candidate::ConfigPatch,
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio::{
    net::TcpListener,
    sync::{Notify, oneshot},
    time::{interval, timeout},
};
use uuid::Uuid;

use super::{
    NativeConsumer, arm_fence, await_serving,
    production::{
        EMBEDDING_KEY, PUBLISHED_KEY, QDRANT_KEY, Rows, SECRET_REFERENCE, point_id,
        publish_credentials,
    },
    with_hub,
};
use crate::{
    family_start::ConfigEpochSource,
    front_door::{
        FrontDoor, FrontDoorState,
        auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture},
        health::BackendState,
        proxy::client_for,
        registry::{FAMILIES, activation_plan},
        routes::RouteTable,
    },
    lifecycle::worker_handshake::RunnerMode,
    mcp::{
        caller_sessions::HubCallerSessions, intercept::NativeTools, registry_hook::NativeToolsSlot,
        routing::BackendTable,
    },
    periodic::{self, AdmissionDeps, Registry},
    serve::{
        embedding_generation::{ServingConsumer, ServingRegistration},
        install_mcp_runtime,
    },
};

const CHANGED_WHILE_BUILDING: &str = "Changed while the switch was building";

async fn composed_context(pool: Arc<Pool>, home: &Path, extensions: Extensions) -> FamilyContext {
    let routes = BTreeMap::from([("memory".to_owned(), RouteBackend::Native)]);
    compose_with_routes(pool, home, extensions, ConfigEpoch::unpublished(), &routes).await
}

async fn compose_with_routes(
    pool: Arc<Pool>,
    home: &Path,
    extensions: Extensions,
    epoch: ConfigEpoch,
    routes: &BTreeMap<String, RouteBackend>,
) -> FamilyContext {
    let (config_publisher, config) = config_channel(epoch);
    let parts = ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(pool),
        config,
        home: home.to_path_buf(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    };
    let activation = activation_plan(FAMILIES, routes);
    FamilyContext::new(
        install_mcp_runtime(parts, &activation)
            .await
            .expect("route fixture runtime installation"),
    )
}

struct StatusOnlyRunner;

impl SwitchRunner for StatusOnlyRunner {
    fn run(&self, _: SwitchRunInput) -> SwitchRun<'_> {
        panic!("reading switch status must not launch the runner")
    }
}

struct FixtureKey(String);

impl KeyResolver for FixtureKey {
    fn resolve<'a>(&'a self, hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async move {
            Ok((hash == self.0).then(|| KeyIdentity {
                user_id: "fixture-user".into(),
                machine_id: "fixture-machine".into(),
                key_id: "fixture-key".into(),
            }))
        })
    }
}

fn switch_routes() -> BTreeMap<String, RouteBackend> {
    BTreeMap::from([("ai-embedding-switch".to_owned(), RouteBackend::Native)])
}

fn switch_door(context: FamilyContext) -> FrontDoor {
    let key = api_key_format::encode(&[7; 32]);
    let auth = AuthState::new(
        "switch-test-secret".into(),
        Some(Arc::new(FixtureKey(api_key_format::hash(&key)))),
        Default::default(),
    )
    .expect("fixture authorization");
    let mut state = FrontDoorState::new(
        "127.0.0.1:9".parse().unwrap(),
        BackendState::Down,
        Arc::new(auth),
    );
    state.client = client_for(StartForm::NoWorker);
    state.context = Arc::new(context);
    let routes = RouteTable::new(FAMILIES, &switch_routes(), &state);
    FrontDoor::new(state, routes)
}

async fn switch_request(
    door: &FrontDoor,
    method: Method,
    operation: &str,
    payload: Option<Value>,
) -> (StatusCode, Value) {
    let key = api_key_format::encode(&[7; 32]);
    let request = Request::builder()
        .method(method)
        .uri(format!("/api/embeddings/switch/{operation}"))
        .header("host", "127.0.0.1:60887")
        .header("authorization", format!("Bearer {key}"));
    let request = if let Some(payload) = payload {
        request
            .header("content-type", "application/json")
            .body(Body::from(payload.to_string()))
    } else {
        request.body(Body::empty())
    }
    .unwrap();
    let response = door
        .handle(request, "127.0.0.1:4100".parse().unwrap(), false)
        .await;
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body = serde_json::from_slice(&body)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&body).into_owned()));
    (status, body)
}

const TARGET_MODEL: &str = "fixture-switch-embedding";
const TARGET_DIM: usize = 1024;

#[derive(Default)]
struct SwitchVectorStore {
    data: Mutex<SwitchVectorData>,
    hold_memory_embedding: AtomicBool,
    memory_embedding_held: Notify,
    release_memory_embedding: Notify,
    hold_tool_upsert: AtomicBool,
    tool_upsert_held: Notify,
    release_tool_upsert: Notify,
}

#[derive(Default)]
struct SwitchVectorData {
    collections: BTreeMap<String, SwitchVectorCollection>,
    aliases: BTreeMap<String, String>,
}

struct SwitchVectorCollection {
    vectors: Value,
    points: BTreeMap<String, Value>,
}

fn matches_vector_terms(point: &Value, terms: &Value) -> bool {
    let terms = terms.as_array().expect("scoped vector terms");
    assert!(!terms.is_empty());
    terms
        .iter()
        .all(|term| point["payload"][term["key"].as_str().unwrap()] == term["match"]["value"])
}

async fn switch_vector_request(
    State(store): State<Arc<SwitchVectorStore>>,
    request: AxumRequest,
) -> (StatusCode, Json<Value>) {
    let (parts, body) = request.into_parts();
    let body = to_bytes(body, 8 * 1024 * 1024).await.unwrap();
    let body = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice::<Value>(&body).unwrap()
    };
    let path = parts.uri.path();
    if path.starts_with("/v1/") {
        assert_eq!(
            parts.headers["authorization"].to_str().unwrap(),
            format!("Bearer {PUBLISHED_KEY}")
        );
    } else {
        assert_eq!(parts.headers.get("api-key").unwrap(), PUBLISHED_KEY);
    }
    if parts.method == Method::GET && path == "/v1/models" {
        return (
            StatusCode::OK,
            Json(json!({"data": [{"id": TARGET_MODEL}]})),
        );
    }
    if parts.method == Method::POST && path == "/v1/embeddings" {
        let inputs = body["input"]
            .as_array()
            .cloned()
            .unwrap_or_else(|| vec![body["input"].clone()]);
        if inputs.iter().any(|input| {
            input
                .as_str()
                .is_some_and(|text| text.contains("joint serving memory fixture"))
        }) && store.hold_memory_embedding.swap(false, Ordering::AcqRel)
        {
            store.memory_embedding_held.notify_one();
            store.release_memory_embedding.notified().await;
        }
        assert_eq!(body["model"], TARGET_MODEL);
        let rows = inputs
            .iter()
            .enumerate()
            .map(|(index, input)| {
                let text = input.as_str().expect("embedding input text");
                let mut vector = vec![0.0_f32; TARGET_DIM];
                vector[usize::from(text.contains("weather is sunny"))] = 1.0;
                json!({"embedding": vector, "index": index})
            })
            .collect::<Vec<_>>();
        return (StatusCode::OK, Json(json!({"data": rows})));
    }
    let collection_path = path.replace("%40", "@");
    let segments: Vec<_> = collection_path.split('/').skip(1).collect();
    if matches!(segments.as_slice(), ["collections", name, "points"] if name.starts_with("tool_embeddings@"))
        && parts.method == Method::PUT
        && store.hold_tool_upsert.swap(false, Ordering::AcqRel)
    {
        store.tool_upsert_held.notify_one();
        store.release_tool_upsert.notified().await;
    }
    let mut data = store.data.lock().unwrap();
    let result = match (parts.method.as_str(), segments.as_slice()) {
        ("GET", ["collections"]) => {
            let collections: Vec<_> = data
                .collections
                .keys()
                .map(|name| json!({"name": name}))
                .collect();
            json!({"collections": collections})
        }
        ("GET", ["aliases"]) => {
            let aliases = data.aliases.iter().map(|(alias, collection)| {
                json!({"alias_name": alias, "collection_name": collection})
            }).collect::<Vec<_>>();
            json!({"aliases": aliases})
        }
        ("POST", ["collections", "aliases"]) => {
            for action in body["actions"].as_array().unwrap() {
                if let Some(create) = action.get("create_alias") {
                    let name = create["alias_name"].as_str().unwrap();
                    let target = create["collection_name"].as_str().unwrap();
                    assert!(data.collections.contains_key(target));
                    assert!(!data.collections.contains_key(name));
                    assert!(data.aliases.insert(name.into(), target.into()).is_none());
                } else {
                    let name = action["delete_alias"]["alias_name"].as_str().unwrap();
                    assert!(data.aliases.remove(name).is_some());
                }
            }
            json!(true)
        }
        ("GET", ["collections", name]) => {
            let target = data.aliases.get(*name).map_or(*name, String::as_str);
            let Some(collection) = data.collections.get(target) else {
                return (StatusCode::NOT_FOUND, Json(json!({"status": "not found"})));
            };
            json!({"config": {"params": {"vectors": collection.vectors}}})
        }
        ("PUT", ["collections", name]) => {
            assert!(!data.aliases.contains_key(*name));
            assert!(
                data.collections
                    .insert(
                        (*name).into(),
                        SwitchVectorCollection {
                            vectors: body["vectors"].clone(),
                            points: BTreeMap::new(),
                        },
                    )
                    .is_none()
            );
            json!(true)
        }
        ("DELETE", ["collections", name]) => {
            assert!(!data.aliases.values().any(|target| target == *name));
            data.collections.remove(*name);
            json!(true)
        }
        ("PUT", ["collections", name, "points"]) => {
            let collection = data.collections.get_mut(*name).unwrap();
            for point in body["points"].as_array().unwrap() {
                let id = point["id"].as_str().unwrap();
                assert_eq!(point["vector"].as_array().unwrap().len(), TARGET_DIM);
                collection.points.insert(id.into(), point.clone());
            }
            json!({"status": "completed"})
        }
        ("POST", ["collections", name, "points", "delete"]) => {
            let collection = data.collections.get_mut(*name).unwrap();
            if let Some(ids) = body["points"].as_array() {
                for id in ids {
                    collection.points.remove(id.as_str().unwrap());
                }
            } else if let Some(selectors) = body["filter"]["should"].as_array() {
                assert!(!selectors.is_empty());
                collection.points.retain(|id, point| {
                    !selectors.iter().any(|selector| {
                        let exemptions = selector["must_not"][0]["has_id"].as_array().unwrap();
                        matches_vector_terms(point, &selector["must"])
                            && !exemptions.iter().any(|exempt| exempt == id.as_str())
                    })
                });
            } else {
                collection
                    .points
                    .retain(|_, point| !matches_vector_terms(point, &body["filter"]["must"]));
            }
            json!({"status": "completed"})
        }
        (method, _) => panic!("unexpected vector fixture request: {method} {path}"),
    };
    (
        StatusCode::OK,
        Json(json!({"status": "ok", "result": result})),
    )
}

async fn production_context(
    pool: Arc<Pool>,
    home: &Path,
    routes: &BTreeMap<String, RouteBackend>,
) -> (FamilyContext, Arc<dyn ConfigEpochSource>) {
    let mut extensions = Extensions::new();
    let source = crate::serve::ai::install_for_routes(&mut extensions, &pool, home, None, routes)
        .expect("production AI composition");
    let epoch = source.read().await.expect("published AI epoch");
    extensions.insert(ActiveCredentials::new(Arc::clone(&pool), home));
    extensions.insert(NativeToolsSlot::default());
    extensions.insert(NativeTools::new(
        ToolRegistry::new(vec![]).unwrap(),
        BackendTable::new([], None).unwrap(),
        Arc::new(HubCallerSessions::new(Arc::clone(&pool))),
    ));
    let context = compose_with_routes(pool, home, extensions, epoch, routes).await;
    // Keep the native AI host's configuration channel open for this serving lifetime.
    (context, source)
}

async fn seed_extra_sources(pool: &Pool, rows: &Rows) -> (Uuid, Uuid, Uuid) {
    let fenced_project = Uuid::new_v4();
    let fenced_memory = Uuid::new_v4();
    let fenced_server = Uuid::new_v4();
    let fenced_tool = Uuid::new_v4();
    let removed_tool = Uuid::new_v4();
    let connection = pool.get().await.unwrap();
    connection.execute(
        "INSERT INTO projects (id, name, deleted_at) VALUES ($1, 'switch-fenced-project', now())",
        &[&fenced_project],
    ).await.unwrap();
    connection
        .execute(
            "INSERT INTO memories (id, project_id, content, memory_type, source_type)
         VALUES ($1, $2, 'fenced switch memory', 'fact', 'manual')",
            &[&fenced_memory, &fenced_project],
        )
        .await
        .unwrap();
    connection
        .execute(
            "INSERT INTO mcp_servers (id, project_id, name, transport, command)
         VALUES ($1, $2, 'switch-fenced-cache', 'stdio', 'unused-fixture-command')",
            &[&fenced_server, &fenced_project],
        )
        .await
        .unwrap();
    connection
        .execute(
            "INSERT INTO tools (id, mcp_server_id, name, description, input_schema)
         VALUES ($1, $2, 'fenced_tool', 'Fenced', '{\"type\": \"object\"}'),
                ($3, $4, 'removed_tool', 'Removed during replay', '{\"type\": \"object\"}')",
            &[&fenced_tool, &fenced_server, &removed_tool, &rows.server],
        )
        .await
        .unwrap();
    (fenced_memory, fenced_tool, removed_tool)
}

async fn persisted_switch_value(pool: &Pool, key: &str) -> Value {
    let value: String = pool
        .get()
        .await
        .unwrap()
        .query_one("SELECT value FROM config_store WHERE key = $1", &[&key])
        .await
        .unwrap()
        .get(0);
    serde_json::from_str(&value).unwrap()
}

async fn publish_fixture_revision(pool: &Pool, token: &str, active_patch: &Value) -> i64 {
    pool.get()
        .await
        .unwrap()
        .query_one(
            "UPDATE config_active_state AS published
         SET revision = stored.revision, published_at = now(),
             state = jsonb_set(published.state, '{active_values}',
                               (published.state -> 'active_values') || $2::text::jsonb)
         FROM config_state AS stored WHERE stored.id IS TRUE AND published.deployment_token = $1
         RETURNING published.revision",
            &[&token, &active_patch.to_string()],
        )
        .await
        .expect("publish the isolated configuration revision")
        .get(0)
}

#[test]
fn native_switch_resumes_a_held_run_through_the_front_door() {
    with_hub(async |pool, _| {
        use std::time::Duration;

        const WATCHDOG: Duration = Duration::from_secs(20);
        let home = tempfile::tempdir().expect("isolated home");
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let api_base = format!("{base}/v1");
        let fixture = Arc::new(SwitchVectorStore::default());
        let router = Router::new()
            .fallback(switch_vector_request)
            .with_state(Arc::clone(&fixture));
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        fixture.hold_memory_embedding.store(true, Ordering::Release);
        let values = json!({
            "ai.embeddings.api_base": api_base,
            "ai.embeddings.model": "fixture-incumbent",
            "ai.embeddings.dim": 3,
            (EMBEDDING_KEY): SECRET_REFERENCE,
            "databases.qdrant.url": base,
            (QDRANT_KEY): SECRET_REFERENCE,
            "databases.falkordb.graph_search": false,
        });
        let (rows, _) = Rows::seed(&pool, &values).await;
        let (fenced_memory, fenced_tool, removed_tool) = seed_extra_sources(&pool, &rows).await;
        let token = publish_credentials(&pool, home.path(), &values).await;
        let (default, _default_source) =
            production_context(Arc::clone(&pool), home.path(), &BTreeMap::new()).await;
        assert!(default.extension::<SwitchRouteInputs>().is_none());
        assert!(default.extension::<EmbeddingSwitchCoordinator>().is_none());
        let _first_fence = arm_fence(&pool, 1).await;

        // Keep the hub and vector service alive while stopping the entire first serving runtime.
        let first_pool = Arc::clone(&pool);
        let first_home = home.path().to_owned();
        let (started_tx, started_rx) = oneshot::channel();
        let (stop_tx, stop_rx) = oneshot::channel();
        let first = tokio::task::spawn_blocking(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let (context, _source) =
                    production_context(first_pool, &first_home, &switch_routes()).await;
                let door = switch_door(context);
                let result = switch_request(
                    &door,
                    Method::POST,
                    "start",
                    Some(json!({
                        "catalog_key": "qwen3-0.6b-q8",
                        "provider": "vllm",
                        "api_base": api_base,
                        "model": TARGET_MODEL,
                    })),
                )
                .await;
                let _ = started_tx.send(result);
                let _ = stop_rx.await;
            });
            // The held blocking HTTP call only computes a vector. Dropping its async
            // consumer prevents it from issuing a point write after runtime teardown.
            runtime.shutdown_background();
        });
        let (status, started) = timeout(WATCHDOG, started_rx).await.unwrap().unwrap();
        assert_eq!(status, StatusCode::OK, "production switch start: {started}");
        assert_eq!(started["status"], "started");
        let run_id = started["run_id"].as_str().unwrap();
        timeout(WATCHDOG, fixture.memory_embedding_held.notified())
            .await
            .expect("building must reach the held memory embedding");
        let tool_collection = format!("tool_embeddings@{run_id}");
        let memory_collection = format!("memories@{run_id}");
        let journal = persisted_switch_value(&pool, "ai.embeddings.switch_run").await;
        assert_eq!(journal["run_id"], run_id);
        assert_eq!(journal["phase"], "building");
        assert_eq!(
            journal["physical_names"],
            json!({
                "memories": memory_collection,
                "tool_embeddings": tool_collection,
            })
        );
        {
            let vector = fixture.data.lock().unwrap();
            assert!(vector.aliases.is_empty());
            assert!(vector.collections[&memory_collection].points.is_empty());
            assert!(vector.collections[&tool_collection].points.is_empty());
        }
        stop_tx.send(()).unwrap();
        timeout(WATCHDOG, first)
            .await
            .expect("first runtime stops with the held request")
            .unwrap();
        fixture.release_memory_embedding.notify_one();
        let _second_fence = arm_fence(&pool, 2).await;

        // Model points left by an earlier fill, then delete their source while
        // the switch is down. The resumed fill cannot see the deleted row.
        let canonical = point_id(&rows.server.to_string(), "removed_tool");
        let legacy = removed_tool.to_string();
        {
            let mut vector = fixture.data.lock().unwrap();
            let points = &mut vector.collections.get_mut(&tool_collection).unwrap().points;
            points.insert(
                canonical.clone(),
                json!({"id": canonical, "payload": {"source_id": removed_tool}}),
            );
            points.insert(legacy.clone(), json!({"id": legacy}));
        }
        pool.fenced_transaction(None, async |transaction| {
            let deleted = transaction
                .execute("DELETE FROM tools WHERE id = $1", &[&removed_tool])
                .await?;
            assert_eq!(deleted, 1, "the downtime fixture must delete its source");
            let sequence = EmbeddingGenerationState::new(Arc::clone(&pool))
                .append_change(transaction, ProjectionSourceKind::Tool, &legacy, true)
                .await
                .expect("record the downtime tombstone");
            assert!(sequence > journal["caught_up_watermark"].as_i64().unwrap());
            Ok::<_, TransactionError>(())
        })
        .await
        .unwrap();

        let unpublished_revision = active_state(&pool, &token).await.unwrap().unwrap().revision;
        {
            let (context, _source) =
                production_context(Arc::clone(&pool), home.path(), &switch_routes()).await;
            let door = switch_door(context);
            let (status, stale) = switch_request(&door, Method::POST, "resume", None).await;
            assert_eq!(
                status,
                StatusCode::SERVICE_UNAVAILABLE,
                "stale resume: {stale}"
            );
        }
        let restart_revision = publish_fixture_revision(&pool, &token, &json!({})).await;
        assert!(restart_revision > unpublished_revision);
        let (context, _source) =
            production_context(Arc::clone(&pool), home.path(), &switch_routes()).await;
        assert_eq!(context.config_epoch().revision, restart_revision);
        let door = switch_door(context.clone());
        let (status, idle) = switch_request(&door, Method::GET, "status", None).await;
        assert_eq!(status, StatusCode::OK, "restarted switch status: {idle}");
        assert_eq!(idle["run_id"], run_id);
        assert_eq!(idle["status"], "building");
        assert_eq!(
            persisted_switch_value(&pool, "ai.embeddings.switch_run").await,
            journal
        );
        assert!(fixture.data.lock().unwrap().aliases.is_empty());

        fixture.hold_tool_upsert.store(true, Ordering::Release);
        let (status, resumed) = switch_request(&door, Method::POST, "resume", None).await;
        assert_eq!(status, StatusCode::OK, "explicit switch resume: {resumed}");
        assert_eq!(resumed["run_id"], run_id);
        timeout(WATCHDOG, fixture.tool_upsert_held.notified())
            .await
            .expect("resumed switch must build real tool points");
        assert!(
            fixture.data.lock().unwrap().aliases.is_empty(),
            "held build must not flip aliases"
        );
        // The held write carries the old description; only the replay sees this one.
        pool.fenced_transaction(None, async |transaction| {
            let changed = transaction
                .execute(
                    "UPDATE tools SET description = $1 WHERE id = $2",
                    &[&CHANGED_WHILE_BUILDING, &rows.tool],
                )
                .await?;
            assert_eq!(changed, 1);
            EmbeddingGenerationState::new(Arc::clone(&pool))
                .append_change(
                    transaction,
                    ProjectionSourceKind::Tool,
                    &rows.tool.to_string(),
                    false,
                )
                .await
                .expect("record the tool changed while building");
            Ok::<_, TransactionError>(())
        })
        .await
        .unwrap();
        // Publish an unrelated configuration write while the service still uses its
        // startup epoch. The active store inputs and incumbent binding stay equal.
        let logging_level = json!("debug");
        let patch = ConfigPatch {
            values: vec![("logging.level".into(), ConfigJson::from(&logging_level))],
            unset: Default::default(),
            secrets: Vec::new(),
        };
        let written = config_write::commit(
            &pool,
            &SecretStore::new(Arc::clone(&pool), home.path().to_owned()),
            &ConfigWrite {
                patch: &patch,
                expected_revision: restart_revision,
                source: "test",
                allow_internal: false,
                namespace: None,
            },
        )
        .await
        .expect("commit unrelated configuration while the tool write is held");
        assert!(written.revision > restart_revision);
        assert_eq!(
            active_state(&pool, &token).await.unwrap().unwrap().revision,
            restart_revision
        );
        assert_eq!(
            publish_fixture_revision(&pool, &token, &json!({"logging.level": logging_level})).await,
            written.revision
        );
        fixture.release_tool_upsert.notify_one();

        let completed = timeout(WATCHDOG, async {
            let mut poll = interval(Duration::from_millis(20));
            loop {
                poll.tick().await;
                let (status, body) = switch_request(&door, Method::GET, "status", None).await;
                assert_eq!(status, StatusCode::OK, "switch completion status: {body}");
                if body["status"] != "running" {
                    break body;
                }
            }
        })
        .await
        .expect("resumed switch must settle");
        assert_eq!(
            completed["status"], "not_found",
            "completed switch must retire its journal: {completed}"
        );
        assert_eq!(context.config_epoch().revision, restart_revision);
        let receipt = persisted_switch_value(&pool, "ai.embeddings.completed_switch").await;
        assert_eq!(receipt["run_id"], run_id);
        let vector = fixture.data.lock().unwrap();
        assert_eq!(vector.aliases["memories"], memory_collection);
        let memories = &vector.collections[&vector.aliases["memories"]].points;
        assert!(memories.contains_key(&rows.memory.to_string()));
        assert!(!memories.contains_key(&fenced_memory.to_string()));
        assert_eq!(vector.aliases["tool_embeddings"], tool_collection);
        let tools = &vector.collections[&tool_collection].points;
        let changed = tools
            .values()
            .find(|point| point["payload"]["source_id"] == json!(rows.tool))
            .expect("the switched collection has the external tool");
        assert_eq!(
            changed["payload"]["description"],
            json!(CHANGED_WHILE_BUILDING)
        );
        assert!(
            !tools
                .values()
                .any(|point| point["payload"]["source_id"] == json!(fenced_tool))
        );
        assert!(
            !tools.contains_key(&canonical),
            "replay must remove the canonical point deleted during downtime"
        );
        assert!(
            !tools.contains_key(&legacy),
            "replay must remove the legacy UUID point deleted during downtime"
        );
        server.abort();
    });
}

#[test]
fn configured_switch_status_is_served_at_the_front_door() {
    with_hub(async |pool, _| {
        let home = tempfile::tempdir().expect("isolated home");
        let mut extensions = Extensions::new();
        extensions.insert(EmbeddingSwitchCoordinator::new(
            Arc::clone(&pool),
            Arc::new(SecretStore::new(
                Arc::clone(&pool),
                home.path().to_path_buf(),
            )),
            Arc::new(StatusOnlyRunner),
        ));
        let key = api_key_format::encode(&[7; 32]);
        let auth = AuthState::new(
            "switch-test-secret".into(),
            Some(Arc::new(FixtureKey(api_key_format::hash(&key)))),
            Default::default(),
        )
        .expect("fixture authorization");
        let mut state = FrontDoorState::new(
            "127.0.0.1:9".parse().unwrap(),
            BackendState::Down,
            Arc::new(auth),
        );
        state.client = client_for(StartForm::NoWorker);
        state.context = Arc::new(composed_context(pool, home.path(), extensions).await);
        let selected = BTreeMap::from([(
            "ai-embedding-switch".to_owned(),
            gobby_core::bootstrap::RouteBackend::Native,
        )]);
        let routes = RouteTable::new(FAMILIES, &selected, &state);
        let door = FrontDoor::new(state, routes);
        let request = Request::get("/api/embeddings/switch/status")
            .header("host", "127.0.0.1:60887")
            .header("authorization", format!("Bearer {key}"))
            .body(Body::empty())
            .unwrap();
        let response = door
            .handle(request, "127.0.0.1:4100".parse().unwrap(), false)
            .await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "configured switch status must reach the native handler through the front door",
        );
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"run_id": null, "status": "not_found", "message": "No embedding switch exists"}),
        );
    });
}

#[test]
fn switch_context_observes_the_native_consumer_serving_generation() {
    with_hub(async |pool, id| {
        let home = tempfile::tempdir().expect("isolated home");
        let fence = arm_fence(&pool, 1).await;
        let consumer = Arc::new(ServingConsumer::new(Arc::new(NativeConsumer)));
        let registration = ServingRegistration::new(Arc::clone(&pool), Arc::clone(&consumer), id);
        let registry = Arc::new(Registry::new(vec![ServingRegistration::group()]));
        let mut extensions = Extensions::new();
        extensions.insert_shared(Arc::clone(&consumer));
        let context = composed_context(pool, home.path(), extensions).await;

        registration.bind(&registry, &fence).unwrap();
        let driver = periodic::start(RunnerMode::Rust, registry, AdmissionDeps { hub: true })
            .expect("start the serving driver");
        let serving = await_serving(|| consumer.current()).await;
        let observed = context
            .extension::<EmbeddingServingSlot>()
            .and_then(|slot| slot.current());
        driver.lease_lost().await;

        let serving = serving.expect("the native consumer publishes a serving generation");
        let observed = observed.expect("the switch context sees the incumbent serving generation");
        assert!(Arc::ptr_eq(&serving, &observed));
    });
}
