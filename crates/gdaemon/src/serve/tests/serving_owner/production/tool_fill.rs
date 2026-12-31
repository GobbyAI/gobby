use std::{sync::atomic::AtomicBool, time::Duration};

use futures_util::poll;
use gobby_core::{
    config::EmbeddingConfig,
    embedding_generation::{
        CapturedEmbeddingConfig, CompletedSwitchRecord, EmbeddingGenerationSnapshot,
        EmbeddingGenerationState, SwitchPhase, serving_binding,
    },
    project::GLOBAL_PROJECT_ID,
    project_fence::ProjectWriteFence,
};
use tokio::sync::Semaphore;

use super::{
    Arc, AtomicUsize, BTreeMap, ConfigEpoch, ConfigEpochPublisher, EXTERNAL_TOOL,
    EmbeddingServingSlot, FAMILY_STOP_BUDGET, IntoResponse, Json, MODEL, Mutex, Next, Notify,
    Ordering, Path, Pool, REVISION, Request, Response, Router, Rows, State, StatusCode,
    TOOL_COLLECTION, TcpListener, Uuid, Value, config_channel, from_fn_with_state, get, json,
    point_id, post, put, qdrant_ok, store_switch_journal, switch_journal, with_hub, write_config,
};
use crate::serve::embedding_generation::tool_fill::{
    FillError, FillStats, SearchState, ServerStats, ToolEmbeddingFill,
};

const EXTERNAL_SERVER: &str = "fixture-external-cache";
const GLOBAL_SERVER: &str = "fixture-global-cache";
const GLOBAL_TOOL: &str = "fixture_global_lookup";
const REFUSED: &str = "fixture refuses this text";

/// Embedding and vector service in one, with a gate on the embedding calls.
struct Services {
    held: AtomicBool,
    gate: Semaphore,
    started: Notify,
    texts: Mutex<Vec<String>>,
    /// Writes between their embedding call and the cleanup after their upsert.
    in_flight: AtomicUsize,
    peak: AtomicUsize,
    vectors_down: AtomicBool,
    allow_refused: AtomicBool,
    points: Mutex<BTreeMap<String, Value>>,
}

impl Services {
    fn new() -> Self {
        Self {
            held: AtomicBool::new(false),
            gate: Semaphore::new(0),
            started: Notify::new(),
            texts: Mutex::default(),
            in_flight: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            vectors_down: AtomicBool::new(false),
            allow_refused: AtomicBool::new(false),
            points: Mutex::default(),
        }
    }

    fn hold(&self) {
        self.held.store(true, Ordering::Relaxed);
    }

    fn release(&self) {
        self.held.store(false, Ordering::Relaxed);
        self.gate.add_permits(1);
    }

    async fn embedding_started(&self) {
        tokio::time::timeout(FAMILY_STOP_BUDGET, self.started.notified())
            .await
            .expect("the fill must reach the embedding service");
    }

    fn embedding_calls(&self) -> usize {
        self.texts.lock().unwrap().len()
    }

    fn stored(&self, server: Uuid, tool: &str) -> bool {
        self.points
            .lock()
            .unwrap()
            .contains_key(&point_id(&server.to_string(), tool))
    }

    fn router(self: &Arc<Self>) -> Router {
        Router::new()
            .route("/v1/embeddings", post(embeddings))
            .route(
                "/collections/{collection}",
                get(|| async {
                    Json(json!({"status": "ok", "result": {"config": {"params": {
                        "vectors": {"size": 3, "distance": "Cosine"}
                    }}}}))
                }),
            )
            .route(
                "/collections/{collection}/points",
                put(write_points).post(retrieve_points),
            )
            .route("/collections/{collection}/points/delete", post(end_write))
            .layer(from_fn_with_state(Arc::clone(self), vector_outage))
            .with_state(Arc::clone(self))
    }
}

async fn vector_outage(
    State(services): State<Arc<Services>>,
    request: Request,
    next: Next,
) -> Response {
    if services.vectors_down.load(Ordering::Relaxed)
        && request.uri().path().starts_with("/collections/")
    {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    next.run(request).await
}

async fn embeddings(State(services): State<Arc<Services>>, Json(body): Json<Value>) -> Response {
    let text = body["input"].to_string();
    services.texts.lock().unwrap().push(text.clone());
    let running = services.in_flight.fetch_add(1, Ordering::Relaxed) + 1;
    services.peak.fetch_max(running, Ordering::Relaxed);
    services.started.notify_one();
    if services.held.load(Ordering::Relaxed) {
        services.gate.acquire().await.unwrap().forget();
    } else {
        overlap().await;
    }
    if text.contains(REFUSED) && !services.allow_refused.load(Ordering::Relaxed) {
        services.in_flight.fetch_sub(1, Ordering::Relaxed);
        return StatusCode::BAD_REQUEST.into_response();
    }
    super::embedding_answer(&body)
}

/// Long enough for a second concurrent write to overlap this one.
async fn overlap() {
    tokio::time::sleep(Duration::from_millis(50)).await;
}

async fn end_write(State(services): State<Arc<Services>>) -> Json<Value> {
    services.in_flight.fetch_sub(1, Ordering::Relaxed);
    qdrant_ok()
}

async fn write_points(
    Path(collection): Path<String>,
    State(services): State<Arc<Services>>,
    Json(body): Json<Value>,
) -> Json<Value> {
    assert_eq!(collection, TOOL_COLLECTION);
    overlap().await;
    let mut points = services.points.lock().unwrap();
    for point in body["points"].as_array().expect("fixture point batch") {
        points.insert(point["id"].as_str().unwrap().to_owned(), point.clone());
    }
    qdrant_ok()
}

async fn retrieve_points(
    State(services): State<Arc<Services>>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let points = services.points.lock().unwrap();
    let hits: Vec<_> = body["ids"]
        .as_array()
        .expect("a presence check uses exact point IDs")
        .iter()
        .filter_map(|id| points.get(id.as_str().unwrap()))
        .collect();
    Json(json!({"status": "ok", "result": hits}))
}

struct FillFixture {
    rows: Rows,
    pool: Arc<Pool>,
    config: Arc<ConfigEpochPublisher>,
    slot: Arc<EmbeddingServingSlot>,
    services: Arc<Services>,
    fill: Arc<ToolEmbeddingFill>,
    server: tokio::task::JoinHandle<()>,
}

impl FillFixture {
    async fn start(pool: Arc<Pool>, instance: Uuid) -> Self {
        Self::start_with(pool, instance, false).await
    }

    async fn start_with(pool: Arc<Pool>, instance: Uuid, completed_switch: bool) -> Self {
        // Enough fence sessions that the pool cannot hide parallel writes.
        pool.grow_at_startup(8).unwrap();
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let services = Arc::new(Services::new());
        let app = services.router();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let config = EmbeddingConfig {
            api_base: format!("{url}/v1"),
            model: MODEL.into(),
            api_key: None,
            query_prefix: None,
            timeout_seconds: 10,
        };
        let run = format!("3-{}", Uuid::new_v4().simple());
        let mut values = json!({
            "ai.embeddings.api_base": config.api_base,
            "ai.embeddings.model": MODEL,
            "ai.embeddings.dim": 3,
            "databases.qdrant.url": url,
        });
        if completed_switch {
            values["ai.embeddings.query_prefix"] = Value::Null;
            values["ai.embeddings.catalog_key"] = json!(run);
        }
        let (rows, watermark) = Rows::seed(&pool, &values).await;
        if completed_switch {
            let record = CompletedSwitchRecord {
                run_id: run.clone(),
                committed_revision: REVISION,
                physical_names: [(TOOL_COLLECTION.into(), TOOL_COLLECTION.into())].into(),
                old_physical_names: Default::default(),
                caught_up_watermark: watermark,
                catalog_key: run,
                target_dim: 3,
                target_model: MODEL.into(),
                target_query_prefix: None,
                target_api_base: Some(config.api_base.clone()),
            };
            pool.get()
                .await
                .unwrap()
                .execute(
                    "INSERT INTO config_store (key, value, revision)
                     VALUES ('ai.embeddings.completed_switch', $1, $2)",
                    &[&json!(record).to_string(), &REVISION],
                )
                .await
                .unwrap();
        }
        let snapshot = EmbeddingGenerationSnapshot::read(&pool).await.unwrap();
        let binding = serving_binding(
            &snapshot,
            CapturedEmbeddingConfig {
                config,
                dim: 3,
                revision: REVISION,
            },
            watermark,
        )
        .expect("fixture has a valid serving binding");
        let slot = Arc::new(EmbeddingServingSlot::default());
        let capture = slot.begin_retarget(&binding).unwrap();
        let lease = EmbeddingGenerationState::new(Arc::clone(&pool)).prepare_serving_lease(
            instance,
            &binding,
            Duration::from_secs(30),
            watermark,
        );
        lease.activate().await.unwrap();
        slot.publish_retarget(capture, binding, Arc::new(lease))
            .unwrap();
        let (publisher, _config) = config_channel(ConfigEpoch {
            revision: REVISION,
            active_values: Arc::new(values.as_object().unwrap().clone()),
        });
        let fill = Arc::new(ToolEmbeddingFill::new(
            Arc::clone(&pool),
            Arc::clone(&slot),
            Arc::clone(&publisher),
            None,
        ));
        Self {
            rows,
            pool,
            config: publisher,
            slot,
            services,
            fill,
            server,
        }
    }

    /// Publish the epoch a config write left behind.
    async fn publish(&self, revision: i64) {
        self.config
            .reload(|| async {
                Ok::<_, std::convert::Infallible>(ConfigEpoch {
                    revision,
                    active_values: self.config.current().active_values,
                })
            })
            .await
            .unwrap();
    }

    async fn execute(
        &self,
        statement: &str,
        values: &[&(dyn tokio_postgres::types::ToSql + Sync)],
    ) {
        self.pool
            .get()
            .await
            .unwrap()
            .execute(statement, values)
            .await
            .unwrap();
    }

    async fn add_project(&self) -> Uuid {
        let id = Uuid::new_v4();
        self.execute(
            "INSERT INTO projects (id, name) VALUES ($1, $2)",
            &[&id, &id.to_string()],
        )
        .await;
        id
    }

    async fn add_server(&self, project: Uuid, name: &str) -> Uuid {
        let id = Uuid::new_v4();
        self.execute(
            "INSERT INTO mcp_servers (id, project_id, name, transport, command)
             VALUES ($1, $2, $3, 'stdio', 'unused-fixture-command')",
            &[&id, &project, &name],
        )
        .await;
        id
    }

    async fn add_tool(&self, server: Uuid, name: &str, description: &str) -> Uuid {
        let id = Uuid::new_v4();
        self.execute(
            "INSERT INTO tools (id, mcp_server_id, name, description) VALUES ($1, $2, $3, $4)",
            &[&id, &server, &name, &description],
        )
        .await;
        id
    }

    async fn add_global_tool(&self) -> Uuid {
        let server = self
            .add_server(GLOBAL_PROJECT_ID.parse().unwrap(), GLOBAL_SERVER)
            .await;
        self.add_tool(server, GLOBAL_TOOL, "Find a shared item")
            .await;
        server
    }
}

impl Drop for FillFixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn embedded(servers: &[(&str, usize)]) -> FillStats {
    FillStats {
        embedded: servers.iter().map(|(_, count)| count).sum(),
        by_server: servers
            .iter()
            .map(|(name, embedded)| {
                let stats = ServerStats {
                    embedded: *embedded,
                    ..Default::default()
                };
                ((*name).to_owned(), stats)
            })
            .collect(),
        ..Default::default()
    }
}

#[test]
fn fill_writes_every_cached_tool_the_project_sees() {
    with_hub(async |pool, instance| {
        let fixture = FillFixture::start(pool, instance).await;
        let global = fixture.add_global_tool().await;
        // The project's own server of the same name hides this one.
        let hidden = fixture
            .add_server(GLOBAL_PROJECT_ID.parse().unwrap(), EXTERNAL_SERVER)
            .await;
        fixture
            .add_tool(hidden, EXTERNAL_TOOL, "Hidden by the project's server")
            .await;
        let foreign = fixture.add_project().await;
        let foreign = fixture.add_server(foreign, "fixture-foreign-cache").await;
        fixture
            .add_tool(foreign, EXTERNAL_TOOL, "Another project's tool")
            .await;

        let stats = fixture.fill.fill(fixture.rows.project).await;

        assert_eq!(
            stats,
            Ok(embedded(&[(EXTERNAL_SERVER, 1), (GLOBAL_SERVER, 1)]))
        );
        assert!(fixture.services.stored(fixture.rows.server, EXTERNAL_TOOL));
        assert!(fixture.services.stored(global, GLOBAL_TOOL));
        assert!(!fixture.services.stored(hidden, EXTERNAL_TOOL));
        assert!(!fixture.services.stored(foreign, EXTERNAL_TOOL));
    });
}

#[test]
fn callers_share_one_fill_that_outlives_the_caller_who_started_it() {
    with_hub(async |pool, instance| {
        let fixture = FillFixture::start(pool, instance).await;
        let project = fixture.rows.project;
        fixture.services.hold();
        let mut starter = Box::pin(fixture.fill.fill(project));
        let mut second = Box::pin(fixture.fill.fill(project));
        let mut third = Box::pin(fixture.fill.fill(project));
        for caller in [&mut starter, &mut second, &mut third] {
            assert!(
                poll!(caller.as_mut()).is_pending(),
                "every caller waits for the shared fill"
            );
        }
        fixture.services.embedding_started().await;
        drop(starter);
        fixture.services.release();

        let expected = Ok(embedded(&[(EXTERNAL_SERVER, 1)]));
        assert_eq!(second.await, expected);
        assert_eq!(third.await, expected);
        assert_eq!(fixture.services.embedding_calls(), 1);
    });
}

#[test]
fn fills_of_several_projects_write_one_tool_at_a_time() {
    with_hub(async |pool, instance| {
        let fixture = FillFixture::start(pool, instance).await;
        let mut projects = vec![fixture.rows.project];
        for _ in 0..3 {
            let project = fixture.add_project().await;
            let server = fixture.add_server(project, EXTERNAL_SERVER).await;
            fixture
                .add_tool(server, EXTERNAL_TOOL, "Find a project item")
                .await;
            projects.push(project);
        }

        let results = futures_util::future::join_all(
            projects.iter().map(|project| fixture.fill.fill(*project)),
        )
        .await;

        for result in results {
            assert_eq!(result, Ok(embedded(&[(EXTERNAL_SERVER, 1)])));
        }
        assert_eq!(fixture.services.embedding_calls(), 4);
        assert_eq!(fixture.services.peak.load(Ordering::Relaxed), 1);
        assert_eq!(fixture.services.in_flight.load(Ordering::Relaxed), 0);
    });
}

#[test]
fn empty_filled_and_unavailable_are_different_answers_without_a_write() {
    with_hub(async |pool, instance| {
        let fixture = FillFixture::start(pool, instance).await;
        let project = fixture.rows.project;
        let empty = fixture.add_project().await;
        assert_eq!(fixture.fill.for_search(empty).await, SearchState::NoTools);
        assert_eq!(fixture.fill.fill(empty).await, Ok(FillStats::default()));
        assert_eq!(fixture.services.embedding_calls(), 0);

        fixture.fill.fill(project).await.expect("fill the project");
        assert_eq!(fixture.fill.for_search(project).await, SearchState::Present);

        fixture.services.vectors_down.store(true, Ordering::Relaxed);
        assert_eq!(
            fixture.fill.for_search(project).await,
            SearchState::Unavailable
        );
        assert_eq!(
            fixture.fill.fill(project).await,
            Err(FillError::Unavailable)
        );

        fixture
            .services
            .vectors_down
            .store(false, Ordering::Relaxed);
        fixture.slot.dispose();
        assert_eq!(
            fixture.fill.for_search(project).await,
            SearchState::Unavailable
        );
        assert_eq!(
            fixture.fill.fill(project).await,
            Err(FillError::Unavailable)
        );
        assert_eq!(
            fixture.services.embedding_calls(),
            1,
            "only the one successful fill may write"
        );
    });
}

#[test]
fn search_starts_one_fill_and_finds_its_points_afterwards() {
    with_hub(async |pool, instance| {
        let fixture = FillFixture::start(pool, instance).await;
        let project = fixture.rows.project;
        fixture.add_global_tool().await;
        // The global point stays searchable while the project's own tool fills.
        let neighbour = fixture.add_project().await;
        assert_eq!(
            fixture.fill.fill(neighbour).await,
            Ok(embedded(&[(GLOBAL_SERVER, 1)]))
        );
        fixture.services.embedding_started().await;

        fixture.services.hold();
        assert_eq!(fixture.fill.for_search(project).await, SearchState::Present);
        fixture.services.embedding_started().await;
        assert_eq!(fixture.fill.for_search(project).await, SearchState::Present);
        let mut running = Box::pin(fixture.fill.fill(project));
        assert!(poll!(running.as_mut()).is_pending());
        fixture.services.release();

        let stats = running.await.unwrap();
        assert_eq!((stats.embedded, stats.skipped, stats.failed), (1, 1, 0));
        assert_eq!(stats.by_server[EXTERNAL_SERVER].embedded, 1);
        assert_eq!(stats.by_server[GLOBAL_SERVER].skipped, 1);
        assert_eq!(fixture.fill.for_search(project).await, SearchState::Present);
        assert_eq!(fixture.services.embedding_calls(), 2);
    });
}

#[test]
fn staged_switch_to_another_model_ends_the_fill_until_it_is_gone() {
    with_hub(async |pool, instance| {
        let fixture = FillFixture::start(pool, instance).await;
        let project = fixture.rows.project;
        let journal = switch_journal(SwitchPhase::Flipping, "fixture-next-model", 3);
        let revision = store_switch_journal(&fixture.pool, Some(&journal)).await;
        fixture.publish(revision).await;
        assert_eq!(fixture.fill.fill(project).await, Err(FillError::Switching));
        assert_eq!(fixture.services.embedding_calls(), 0);

        let revision = store_switch_journal(&fixture.pool, None).await;
        fixture.publish(revision).await;
        assert_eq!(
            fixture.fill.fill(project).await,
            Ok(embedded(&[(EXTERNAL_SERVER, 1)]))
        );
    });
}

#[test]
fn fill_goes_on_after_a_completed_switch_and_an_unrelated_config_write() {
    with_hub(async |pool, instance| {
        let fixture = FillFixture::start_with(pool, instance, true).await;
        let revision = write_config(&fixture.pool, "logging.level", json!("debug")).await;
        fixture.publish(revision).await;
        assert_eq!(
            fixture.fill.fill(fixture.rows.project).await,
            Ok(embedded(&[(EXTERNAL_SERVER, 1)]))
        );
    });
}

#[test]
fn fill_refuses_a_binding_whose_model_changed() {
    with_hub(async |pool, instance| {
        let fixture = FillFixture::start(pool, instance).await;
        let revision = write_config(
            &fixture.pool,
            "ai.embeddings.model",
            json!("fixture-next-model"),
        )
        .await;
        fixture.publish(revision).await;
        assert_eq!(
            fixture.fill.fill(fixture.rows.project).await,
            Err(FillError::Unavailable)
        );
        assert_eq!(fixture.services.embedding_calls(), 0);
    });
}

#[test]
fn refused_tool_is_counted_and_the_others_are_written() {
    with_hub(async |pool, instance| {
        let fixture = FillFixture::start(pool, instance).await;
        fixture
            .add_tool(fixture.rows.server, "fixture_refused", REFUSED)
            .await;

        let stats = fixture
            .fill
            .fill(fixture.rows.project)
            .await
            .expect("one refused tool does not end the fill");

        assert_eq!((stats.embedded, stats.skipped, stats.failed), (1, 0, 1));
        assert_eq!(
            stats.by_server[EXTERNAL_SERVER],
            ServerStats {
                embedded: 1,
                skipped: 0,
                failed: 1
            }
        );
        assert!(fixture.services.stored(fixture.rows.server, EXTERNAL_TOOL));
        let [error] = stats.errors.as_slice() else {
            panic!("one error for the refused tool, got {:?}", stats.errors);
        };
        assert!(error.starts_with("fixture-external-cache/fixture_refused: "));
        assert!(!error.contains("http"), "no service address in {error}");
    });
}

#[test]
fn search_resumes_partial_fill_without_reembedding_the_existing_tool() {
    with_hub(async |pool, instance| {
        let fixture = FillFixture::start(pool, instance).await;
        let project = fixture.rows.project;
        let server = fixture.rows.server;
        let missing = "fixture_missing_after_partial_fill";
        fixture.add_tool(server, missing, REFUSED).await;

        let partial = fixture.fill.fill(project).await.unwrap();
        assert_eq!((partial.embedded, partial.failed), (1, 1));
        assert!(fixture.services.stored(server, EXTERNAL_TOOL));
        assert!(!fixture.services.stored(server, missing));
        let first_id = point_id(&server.to_string(), EXTERNAL_TOOL);
        let first_point = fixture.services.points.lock().unwrap()[&first_id].clone();
        let calls_before = fixture.services.embedding_calls();
        fixture
            .services
            .allow_refused
            .store(true, Ordering::Relaxed);

        assert_eq!(fixture.fill.for_search(project).await, SearchState::Present);
        tokio::time::timeout(FAMILY_STOP_BUDGET, async {
            while !fixture.services.stored(server, missing) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("lazy fill should converge after the embedding provider recovers");

        assert_eq!(fixture.services.embedding_calls(), calls_before + 1);
        assert_eq!(
            fixture.services.points.lock().unwrap()[&first_id],
            first_point
        );
    });
}

#[test]
fn tool_deleted_during_the_fill_is_skipped() {
    with_hub(async |pool, instance| {
        let fixture = FillFixture::start(pool, instance).await;
        let other = fixture
            .add_tool(fixture.rows.server, "fixture_other", "Find another item")
            .await;
        fixture.services.hold();
        let mut running = Box::pin(fixture.fill.fill(fixture.rows.project));
        assert!(poll!(running.as_mut()).is_pending());
        fixture.services.embedding_started().await;
        let first = fixture.services.texts.lock().unwrap()[0].clone();
        let waiting = if first.contains(EXTERNAL_TOOL) {
            other
        } else {
            fixture.rows.tool
        };
        fixture
            .execute("DELETE FROM tools WHERE id = $1", &[&waiting])
            .await;
        fixture.services.release();

        let stats = running.await.expect("a deleted tool does not end the fill");
        assert_eq!((stats.embedded, stats.skipped, stats.failed), (1, 1, 0));
        assert!(stats.errors.is_empty());
        assert_eq!(fixture.services.embedding_calls(), 1);
    });
}

#[test]
fn busy_project_fence_counts_the_tool_as_failed_without_a_retry() {
    with_hub(async |pool, instance| {
        let fixture = FillFixture::start(pool, instance).await;
        let project = fixture.rows.project;
        let stats = ProjectWriteFence::new(Arc::clone(&fixture.pool))
            .exclusive(project, Duration::from_secs(5), fixture.fill.fill(project))
            .await
            .expect("hold the real project fence")
            .expect("a busy project does not end the fill");
        assert_eq!((stats.embedded, stats.skipped, stats.failed), (0, 0, 1));
        assert_eq!(stats.errors.len(), 1);
        assert_eq!(fixture.fill.write_attempts.load(Ordering::Relaxed), 1);
        assert_eq!(fixture.services.embedding_calls(), 0);

        assert_eq!(
            fixture.fill.fill(project).await,
            Ok(embedded(&[(EXTERNAL_SERVER, 1)]))
        );
    });
}
