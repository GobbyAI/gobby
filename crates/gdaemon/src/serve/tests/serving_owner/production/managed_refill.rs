use super::*;
use futures_util::FutureExt;
use std::{panic::AssertUnwindSafe, sync::atomic::AtomicBool, time::Duration};

use gobby_core::mcp::ToolCaller;

use crate::serve::embedding_generation::tool_fill::{SearchState, ToolEmbeddingFill};

const VECTOR_URL: &str = "http://127.0.0.1:26333";
const REFUSED_MEMORY: &str = "managed refill interrupted record";
const WAIT: Duration = Duration::from_secs(15);

#[derive(Default)]
struct Embedder {
    block_first: AtomicBool,
    release: Notify,
    refuse: AtomicBool,
    refused: Notify,
    calls: AtomicUsize,
}

async fn embed(State(embedder): State<Arc<Embedder>>, Json(body): Json<Value>) -> Response {
    embedder.calls.fetch_add(1, Ordering::Relaxed);
    if embedder.block_first.swap(false, Ordering::Relaxed) {
        embedder.release.notified().await;
    }
    if embedder.refuse.load(Ordering::Relaxed) && body["input"].to_string().contains(REFUSED_MEMORY)
    {
        embedder.refused.notify_one();
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    embedding_answer(&body)
}

struct Collections {
    memory: String,
    tools: String,
    http: reqwest::Client,
}

impl Collections {
    fn new(run: &str) -> Self {
        Self {
            memory: format!("{MEMORY_COLLECTION}@{run}"),
            tools: format!("{TOOL_COLLECTION}@{run}"),
            http: reqwest::Client::new(),
        }
    }

    fn url(&self, collection: &str) -> String {
        format!("{VECTOR_URL}/collections/{collection}")
    }

    async fn cleanup(&self) {
        for name in [&self.memory, &self.tools] {
            let response = self.http.delete(self.url(name)).send().await.unwrap();
            assert!(response.status().is_success() || response.status() == StatusCode::NOT_FOUND);
        }
    }

    async fn point(&self, memory: Uuid) -> Option<Value> {
        let response = self
            .http
            .get(format!(
                "{}/points/{memory}?with_vector=true",
                self.url(&self.memory)
            ))
            .send()
            .await
            .unwrap();
        if response.status() == StatusCode::NOT_FOUND {
            return None;
        }
        Some(
            response
                .error_for_status()
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()["result"]
                .clone(),
        )
    }

    async fn assert_schema(&self) {
        for name in [&self.memory, &self.tools] {
            let body: Value = self
                .http
                .get(self.url(name))
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            let vectors = &body["result"]["config"]["params"]["vectors"];
            assert_eq!(vectors["size"], 3, "{name}");
            assert_eq!(vectors["distance"], "Cosine", "{name}");
        }
    }
}

async fn start(
    pool: &Arc<Pool>,
    values: &Value,
    daemon: Uuid,
    lease: i64,
    revision: i64,
    home: &FsPath,
) -> (Arc<ServingConsumer>, Arc<Registry>, FamilyContext) {
    let (config_publisher, config) = config_channel(ConfigEpoch {
        revision,
        active_values: Arc::new(values.as_object().unwrap().clone()),
    });
    let mut extensions = Extensions::new();
    extensions.insert(NativeToolsSlot::default());
    extensions.insert(NativeTools::new(
        ToolRegistry::new(vec![Box::new(Catalog)]).unwrap(),
        BackendTable::new([], None).unwrap(),
        Arc::new(HubCallerSessions::new(Arc::clone(pool))),
    ));
    let activation = activation_plan(
        &[&gobby_memory::MEMORY],
        &BTreeMap::from([("memory".into(), RouteBackend::Native)]),
    );
    let context = FamilyContext::new(
        install_mcp_runtime(
            ContextParts {
                publisher: FamilyContext::unconfigured().publisher(),
                backend: None,
                lease: None,
                budget: None,
                serve_pool: Some(Arc::clone(pool)),
                config,
                home: home.to_path_buf(),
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
    let consumer = context.extension::<ServingConsumer>().unwrap();
    let fence = arm_fence(pool, lease).await;
    let registry = Arc::new(Registry::new(vec![ServingRegistration::group()]));
    ServingRegistration::new(Arc::clone(pool), Arc::clone(&consumer), daemon)
        .with_memory_refill(context.clone())
        .bind(&registry, &fence)
        .unwrap();
    (consumer, registry, context)
}

async fn flag(pool: &Pool, id: Uuid) -> (bool, String) {
    let row = pool
        .get()
        .await
        .unwrap()
        .query_one(
            "SELECT vector_needs_reindex, updated_at::text FROM memories WHERE id = $1",
            &[&id],
        )
        .await
        .unwrap();
    (row.get(0), row.get(1))
}

async fn wait_until_indexed(pool: &Pool, collections: &Collections, memory: Uuid) -> Value {
    tokio::time::timeout(WAIT, async {
        loop {
            if let Some(point) = collections.point(memory).await
                && !flag(pool, memory).await.0
            {
                return point;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("pending memory should be indexed and its flag cleared")
}

#[derive(Clone, Copy)]
enum Case {
    Missing,
    Empty,
    Interrupted,
    Invalid,
    Stale,
}

async fn exercise(pool: Arc<Pool>, daemon: Uuid, case: Case) {
    let run = format!("3-{}", Uuid::new_v4().simple());
    let collections = Collections::new(&run);
    let embedder = Arc::new(Embedder {
        block_first: AtomicBool::new(matches!(case, Case::Missing)),
        ..Default::default()
    });
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let values = json!({
        "ai.embeddings.api_base": format!("http://{}/v1", listener.local_addr().unwrap()),
        "ai.embeddings.model": MODEL,
        "ai.embeddings.dim": 3,
        "ai.embeddings.query_prefix": null,
        "ai.embeddings.catalog_key": run,
        "databases.qdrant.url": VECTOR_URL,
        "databases.falkordb.graph_search": false,
    });
    let app = Router::new()
        .route("/v1/embeddings", post(embed))
        .with_state(Arc::clone(&embedder));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let result = AssertUnwindSafe(async {
        let home = tempfile::tempdir().unwrap();
        let (rows, watermark) = Rows::seed(&pool, &values).await;
        let receipt = json!({
            "run_id": run,
            "committed_revision": REVISION,
            "physical_names": {"memories": collections.memory, "tool_embeddings": collections.tools},
            "old_physical_names": {},
            "caught_up_watermark": watermark,
            "catalog_key": values["ai.embeddings.catalog_key"],
            "target_dim": if matches!(case, Case::Invalid) { 4 } else { 3 },
            "target_model": MODEL,
            "target_query_prefix": null,
            "target_api_base": values["ai.embeddings.api_base"],
        });
        pool.get().await.unwrap().execute(
            "INSERT INTO config_store (key,value,revision) VALUES ('ai.embeddings.completed_switch',$1,$2)",
            &[&receipt.to_string(), &REVISION],
        ).await.unwrap();
        let interrupted = Uuid::from_u128(u128::MAX);
        if matches!(case, Case::Interrupted) {
            embedder.refuse.store(true, Ordering::Relaxed);
            pool.get().await.unwrap().execute(
                "INSERT INTO memories (id, project_id, content, memory_type, source_type)
                 VALUES ($1, $2, $3, 'fact', 'manual')",
                &[&interrupted, &rows.project, &REFUSED_MEMORY],
            ).await.unwrap();
        }
        let before = flag(&pool, rows.memory).await;
        assert!(!before.0);
        if matches!(case, Case::Empty) {
            for name in [&collections.memory, &collections.tools] {
                collections.http.put(collections.url(name))
                    .json(&json!({"vectors": {"size": 3, "distance": "Cosine"}}))
                    .send().await.unwrap().error_for_status().unwrap();
            }
        }
        let revision = if matches!(case, Case::Stale) { REVISION - 1 } else { REVISION };
        let (owner, registry, context) = start(&pool, &values, daemon, 1, revision, home.path()).await;
        let memory = gobby_memory::MemoryFamily::record_fixture();
        gobby_core::route_family::RouteFamily::<()>::start(&memory, &context).await.unwrap();
        let project = rows.project.to_string();
        let seed = memory.resolve_memory_fixture(&rows.memory.to_string(), Some(&project)).await.unwrap();
        assert_eq!(seed["id"], json!(rows.memory));
        if matches!(case, Case::Interrupted) {
            let other = memory.resolve_memory_fixture(&interrupted.to_string(), Some(&project)).await.unwrap();
            assert_eq!(other["id"], json!(interrupted));
        }
        let driver = periodic::start(RunnerMode::Rust, registry, AdmissionDeps { hub: true }).unwrap();
        if matches!(case, Case::Invalid | Case::Stale) {
            let error = tokio::time::timeout(WAIT, async {
                loop {
                    match owner.retarget().await {
                        Err(EmbeddingGenerationError::Unavailable) => tokio::task::yield_now().await,
                        other => break other.unwrap_err(),
                    }
                }
            }).await.unwrap();
            driver.lease_lost().await;
            assert!(if matches!(case, Case::Invalid) {
                matches!(error, EmbeddingGenerationError::InvalidCompletion)
            } else {
                matches!(error, EmbeddingGenerationError::StaleRetarget)
            });
            assert!(owner.current().is_none());
            assert!(acknowledgements(&pool, daemon).await.is_empty());
            assert_eq!(flag(&pool, rows.memory).await, before);
            for name in [&collections.memory, &collections.tools] {
                assert_eq!(collections.http.get(collections.url(name)).send().await.unwrap().status(), StatusCode::NOT_FOUND);
            }
            return;
        }

        let serving = await_serving(|| owner.current()).await;
        if serving.is_none() {
            driver.lease_lost().await;
            panic!("managed startup must publish its slot after creating both physical collections");
        }
        collections.assert_schema().await;
        let binding = serving.unwrap();
        assert_eq!(acknowledgements(&pool, daemon).await,
            [(binding.binding.generation.clone(), REVISION, true)]);
        embedder.release.notify_one();
        let first = wait_until_indexed(&pool, &collections, rows.memory).await;
        assert_eq!(first["payload"]["project_id"], json!(rows.project));
        assert_eq!(flag(&pool, rows.memory).await, before);
        if matches!(case, Case::Missing) {
            let tools = context.extension::<ToolEmbeddingFill>().unwrap();
            assert_eq!(tools.for_search(rows.project).await, SearchState::Generating);
            tokio::time::timeout(WAIT, async {
                while tools.for_search(rows.project).await != SearchState::Present {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await
            .expect("the recreated tool collection should refill lazily");
            let point: Value = collections.http
                .get(format!("{}/points/{}", collections.url(&collections.tools), point_id(&rows.server.to_string(), EXTERNAL_TOOL)))
                .send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
            assert_eq!(point["result"]["payload"]["source_id"], json!(rows.tool));
        }
        if matches!(case, Case::Interrupted) {
            tokio::time::timeout(WAIT, embedder.refused.notified()).await.unwrap();
            assert!(owner.current().is_some(), "a failed embed must leave serving available");
            assert!(flag(&pool, interrupted).await.0);
            assert!(collections.point(interrupted).await.is_none());
            let caller = ToolContext {
                project_id: Some(project),
                caller: Some(ToolCaller::ApiKey {
                    user_id: "managed-refill-fixture".to_owned(),
                }),
                ..Default::default()
            };
            let deleted = memory.write_tool_fixture("delete_memory", &caller, json!({"memory_id": rows.memory})).await.unwrap();
            assert_eq!(deleted["success"], true, "{deleted}");
            assert!(collections.point(rows.memory).await.is_none());
        }
        driver.lease_lost().await;
        embedder.refuse.store(false, Ordering::Relaxed);
        let calls = embedder.calls.load(Ordering::Relaxed);
        let (owner, registry, _) = start(&pool, &values, daemon, 2, REVISION, home.path()).await;
        let driver = periodic::start(RunnerMode::Rust, registry, AdmissionDeps { hub: true }).unwrap();
        assert!(await_serving(|| owner.current()).await.is_some());
        if matches!(case, Case::Interrupted) {
            assert_eq!(wait_until_indexed(&pool, &collections, interrupted).await["id"], json!(interrupted));
            assert!(collections.point(rows.memory).await.is_none());
        } else {
            assert_eq!(embedder.calls.load(Ordering::Relaxed), calls);
            assert_eq!(collections.point(rows.memory).await, Some(first));
        }
        driver.lease_lost().await;
    }).catch_unwind().await;
    server.abort();
    collections.cleanup().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[test]
fn managed_start_restores_missing_collections() {
    // The blocked embed holds a row session and project permit. Observe the ack independently.
    super::super::with_hub_pool_size(3, async |pool, daemon| {
        exercise(pool, daemon, Case::Missing).await
    });
}

#[test]
fn managed_start_repairs_compatibly_empty_memory() {
    with_hub(async |pool, daemon| exercise(pool, daemon, Case::Empty).await);
}

#[test]
fn managed_start_resumes_pending_memory_after_restart_and_delete() {
    with_hub(async |pool, daemon| exercise(pool, daemon, Case::Interrupted).await);
}

#[test]
fn managed_start_refuses_invalid_completion_without_mutation() {
    with_hub(async |pool, daemon| exercise(pool, daemon, Case::Invalid).await);
}

#[test]
fn managed_start_refuses_stale_generation_without_mutation() {
    with_hub(async |pool, daemon| exercise(pool, daemon, Case::Stale).await);
}
