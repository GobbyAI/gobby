use super::*;

use anyhow::Context;
use axum::{
    Router,
    http::{HeaderMap, StatusCode},
    routing::post,
};
use gobby_ai::{
    AiState,
    config::{AiConfigSnapshot, SecretSource},
    host::{AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError},
    llm::TextGenerationService,
};
use gobby_core::config::EmbeddingConfig;
use gobby_core::embedding_generation::{
    CapturedEmbeddingConfig, EmbeddingGenerationSnapshot, EmbeddingGenerationState,
    EmbeddingServingSlot, serving_binding,
};
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, LeaseState, config_channel};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::Pool;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_core::write_fence::WriteFence;
use gobby_runtime::{config::ActiveState, secrets::SecretError};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};

const TOKEN: &str = "memory-background-fixture";

struct StopServer(tokio::task::AbortHandle);

impl Drop for StopServer {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[tokio::test]
async fn native_memory_reconcile_replaces_its_python_segment_on_a_hub() -> anyhow::Result<()> {
    assert!(
        has_background_owner("memory-reconcile", "memory-reconcile")?,
        "missing native owner for memory-reconcile"
    );
    Ok(())
}

#[tokio::test]
async fn native_graph_queue_replaces_its_python_segment_on_a_hub() -> anyhow::Result<()> {
    assert!(
        has_background_owner("session-kg", "graph-queue")?,
        "missing native owner for graph-queue"
    );
    Ok(())
}

#[test]
fn memory_reconcile_worker_row_keeps_its_startup_offset_and_daily_period() {
    let row = row(crate::periodic::steps::groups(), "memory-reconcile");
    assert_eq!(row.cadence.first_run, Duration::from_secs(221));
    assert_eq!(row.cadence.next, Duration::from_secs(24 * 60 * 60));
    assert_eq!(
        row.segments,
        [SegmentSpec::Python {
            steps: vec!["memory-reconcile".to_owned()]
        }]
    );
}

#[test]
fn graph_queue_worker_row_keeps_core_services_and_its_existing_period() {
    let row = row(crate::periodic::steps::groups(), "session-kg");
    assert_eq!(row.slots, [RecoverySlot::CoreServices]);
    assert_eq!(row.cadence.first_run, Duration::ZERO);
    assert_eq!(row.cadence.next, Duration::from_secs(30 * 60));
    assert_eq!(
        row.segments,
        [SegmentSpec::Python {
            steps: vec!["graph-queue".to_owned()]
        }]
    );
}

fn row(rows: Vec<GroupSpec>, group: &str) -> GroupSpec {
    rows.into_iter()
        .find(|row| row.group == group)
        .expect("background group row")
}

fn has_background_owner(group: &str, step: &str) -> anyhow::Result<bool> {
    const LAZY_URL: &str = "postgresql://127.0.0.1:1/memory_background_fixture";
    let home = tempfile::tempdir()?;
    let fence = WriteFence::new(TOKEN, 1);
    let pool = crate::native_pools::build_serve(LAZY_URL)?.with_fence(fence.clone());
    let (family, _lease, _progress) = active_family(
        home.path(),
        Arc::new(pool),
        Default::default(),
        Extensions::new(),
    );
    for (native_memory, hub) in [(false, true), (true, false)] {
        let registry = registry(&family, LAZY_URL, &fence, native_memory, hub);
        assert!(
            registry.native(step).is_none(),
            "unexpected native owner for {step}"
        );
        assert_eq!(
            row(registry.groups(), group).segments,
            [SegmentSpec::Python {
                steps: vec![step.to_owned()]
            }]
        );
    }
    let registry = registry(&family, LAZY_URL, &fence, true, true);
    Ok(registry.native(step).is_some()
        && matches!(
            row(registry.groups(), group).segments.as_slice(),
            [SegmentSpec::Native { step: name, skip_rest_on_error: false, .. }] if name == step
        ))
}

fn registry(
    family: &FamilyContext,
    url: &str,
    fence: &WriteFence,
    native_memory: bool,
    hub: bool,
) -> Registry {
    let entries: Vec<_> = crate::periodic::natives::registered().copied().collect();
    let families = if native_memory {
        BTreeSet::from(["memory"])
    } else {
        BTreeSet::new()
    };
    let context = NativeContext {
        database_url: url,
        home: family.home(),
        fence: Some(fence),
        family: Some(family),
        native_families: Some(&families),
        clock: None,
    };
    let registry = Registry::new(crate::periodic::steps::groups());
    super::super::bind_natives(&registry, &entries, &context, &families, hub);
    registry
}

#[tokio::test]
async fn native_memory_reconcile_retries_only_with_current_repair_and_active_lease()
-> anyhow::Result<()> {
    let database = database().await?;
    let home = tempfile::tempdir()?;
    let fence = WriteFence::new(TOKEN, 1);
    let pool =
        Arc::new(crate::native_pools::build_serve(database.url())?.with_fence(fence.clone()));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let vector_url = format!("http://{}", listener.local_addr()?);
    let requests = Arc::new(AtomicUsize::new(0));
    let scrolls = Arc::clone(&requests);
    let app = Router::new().route(
        "/collections/{collection}/points/scroll",
        post(move || async move {
            scrolls.fetch_add(1, Ordering::Relaxed);
            StatusCode::SERVICE_UNAVAILABLE
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let _stop_server = StopServer(server.abort_handle());
    let snapshot = EmbeddingGenerationSnapshot::read(&pool).await?;
    let binding = serving_binding(
        &snapshot,
        CapturedEmbeddingConfig {
            config: EmbeddingConfig {
                api_base: format!("{vector_url}/v1"),
                model: "memory-background-fixture".into(),
                api_key: None,
                query_prefix: None,
                timeout_seconds: 5,
            },
            dim: 3,
            revision: snapshot.revision,
        },
        0,
    )?;
    let serving = Arc::new(
        EmbeddingGenerationState::new(Arc::clone(&pool)).prepare_serving_lease(
            uuid::Uuid::new_v4(),
            &binding,
            Duration::from_secs(60),
            0,
        ),
    );
    serving.activate().await?;
    let slot = Arc::new(EmbeddingServingSlot::default());
    let retarget = slot.begin_retarget(&binding)?;
    slot.publish_retarget(retarget, binding, serving)?;
    let mut extensions = Extensions::new();
    extensions.insert_shared(slot);
    let (family, lease, progress) = active_family(
        home.path(),
        pool,
        serde_json::Map::from_iter([("databases.qdrant.url".into(), json!(vector_url))]),
        extensions,
    );
    let registry = registry(&family, database.url(), &fence, true, true);
    let owner = registry
        .native("memory-reconcile")
        .context("missing native memory-reconcile binding")?;
    let (_stop, stopped) = watch::channel(false);
    let run = || owner.run(NativeStop(stopped.clone()), None, None);

    progress.begin_attempt(1);
    assert_eq!(run().await.next_delay, None, "repair is still pending");
    assert_eq!(requests.load(Ordering::Relaxed), 0);
    progress.succeed(1, RecoverySlot::MemoryProjectionRepair);
    assert_eq!(run().await.next_delay, Some(Duration::from_secs(5 * 60)));
    assert_eq!(requests.load(Ordering::Relaxed), 1);

    lease.send_replace(LeaseState::Lost);
    assert_eq!(run().await.next_delay, None, "inactive lease");
    progress.begin_attempt(2);
    progress.succeed(1, RecoverySlot::MemoryProjectionRepair);
    lease.send_replace(LeaseState::Active);
    assert_eq!(run().await.next_delay, None, "stale repair receipt");
    assert_eq!(requests.load(Ordering::Relaxed), 1);
    progress.succeed(2, RecoverySlot::MemoryProjectionRepair);
    assert_eq!(run().await.next_delay, Some(Duration::from_secs(5 * 60)));
    assert_eq!(requests.load(Ordering::Relaxed), 2);
    Ok(())
}

#[tokio::test]
async fn native_graph_queue_completes_a_pending_memory_only_after_repair() -> anyhow::Result<()> {
    let database = database().await?;
    let home = tempfile::tempdir()?;
    let fence = WriteFence::new(TOKEN, 1);
    let pool =
        Arc::new(crate::native_pools::build_serve(database.url())?.with_fence(fence.clone()));
    let project = uuid::Uuid::new_v4();
    let memory = uuid::Uuid::new_v4();
    let db = pool.get().await?;
    db.execute(
        "INSERT INTO projects (id, name) VALUES ($1, 'Queue fixture')",
        &[&project],
    )
    .await?;
    db.execute(
        "INSERT INTO memories (id, project_id, content, graph_processed, graph_status)
         VALUES ($1, $2, 'No named entities', false, 'pending')",
        &[&memory, &project],
    )
    .await?;
    db.batch_execute(
        "INSERT INTO prompts (id, name, content, variables, scope) VALUES
         (gen_random_uuid(), 'memory/extract_entities', '{{ content }}', '{}', 'global'),
         (gen_random_uuid(), 'memory/extract_relations', '{{ content }}', '{}', 'global'),
         (gen_random_uuid(), 'memory/delete_relations', 'No stale relations.', '{}', 'global')",
    )
    .await?;
    drop(db);
    let settings = json!({
        "databases.falkordb.host": "127.0.0.1",
        "databases.falkordb.port": 1,
        "databases.falkordb.password": "unused-graph-fixture",
        "databases.falkordb.graph_name": "unused_graph_fixture",
        "memory.kg.candidates": ["endpoint:graph-fixture/graph-model"],
        "ai.generation.endpoints.graph-fixture.api_base": "http://127.0.0.1:1/v1",
        "ai.generation.endpoints.graph-fixture.model": "graph-model",
        "ai.generation.endpoints.graph-fixture.protocol": "openai-compatible"
    });
    let snapshot = AiConfigSnapshot::from_active(
        ActiveState {
            revision: 1,
            document: serde_json::from_value(json!({
                "active_values": settings,
                "active_bindings": {},
                "desired_values": {},
                "desired_bindings": {},
                "desired_overrides": {},
                "pending_restart_keys": [],
                "failed_live_keys": {}
            }))?,
        },
        "memory-background-fixture",
    )
    .expect("fixture AI configuration is valid");
    let (_config, ai_config) = watch::channel(Some(Arc::new(snapshot)));
    let host = Arc::new(EmptyGraphExtraction::default());
    let ai = AiState::new(ai_config, host.clone(), host.clone());
    let mut extensions = Extensions::new();
    extensions.insert(gobby_memory::serve_handles::GraphGeneration(Arc::new(
        TextGenerationService::new(ai),
    )));
    let (family, lease, progress) = active_family(
        home.path(),
        Arc::clone(&pool),
        settings.as_object().context("graph settings")?.clone(),
        extensions,
    );
    let registry = registry(&family, database.url(), &fence, true, true);
    let owner = registry
        .native("graph-queue")
        .context("missing native graph-queue binding")?;
    let (_stop, stopped) = watch::channel(false);
    let run = || owner.run(NativeStop(stopped.clone()), None, None);
    let status = || async {
        let row = pool
            .get()
            .await?
            .query_one(
                "SELECT graph_status FROM memories WHERE id = $1",
                &[&memory],
            )
            .await?;
        Ok::<String, anyhow::Error>(row.get(0))
    };

    progress.begin_attempt(1);
    run().await;
    assert_eq!(status().await?, "pending");
    progress.succeed(1, RecoverySlot::MemoryProjectionRepair);
    lease.send_replace(LeaseState::Lost);
    run().await;
    assert_eq!(status().await?, "pending");
    progress.begin_attempt(2);
    progress.succeed(1, RecoverySlot::MemoryProjectionRepair);
    lease.send_replace(LeaseState::Active);
    run().await;
    assert_eq!(status().await?, "pending");
    assert_eq!(host.0.load(Ordering::Relaxed), 0);

    progress.succeed(2, RecoverySlot::MemoryProjectionRepair);
    let outcome = run().await;
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(status().await?, "completed");
    assert_eq!(host.0.load(Ordering::Relaxed), 1);
    Ok(())
}

#[derive(Default)]
struct EmptyGraphExtraction(AtomicUsize);

impl AiHost for EmptyGraphExtraction {
    fn send(&self, _: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Box::pin(async {
            Ok(HostResponse {
                status: StatusCode::OK,
                headers: HeaderMap::new(),
                body: json!({"choices": [{"message": {"content": "{\"entities\":[]}"}}]})
                    .to_string()
                    .into(),
            })
        })
    }

    fn run(&self, _: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        panic!("graph extraction uses the fixture generation endpoint")
    }

    fn which(&self, _: &str) -> Option<PathBuf> {
        None
    }

    fn jitter(&self, low: f64, _: f64) -> f64 {
        low
    }
}

impl SecretSource for EmptyGraphExtraction {
    fn open_sealed<'a>(
        &'a self,
        _: &'a str,
        _: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        panic!("fixture generation is keyless")
    }

    fn secret<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        Box::pin(async { Ok(None) })
    }
}

fn active_family(
    home: &Path,
    pool: Arc<Pool>,
    values: serde_json::Map<String, Value>,
    mut extensions: Extensions,
) -> (FamilyContext, watch::Sender<LeaseState>, RecoveryProgress) {
    let progress = RecoveryProgress::new();
    extensions.insert(progress.clone());
    extensions.insert(gobby_memory::graph::MaintenanceCoordination::default());
    let (lease, lease_state) = watch::channel(LeaseState::Active);
    let (config_publisher, config) = config_channel(ConfigEpoch {
        revision: 1,
        active_values: Arc::new(values),
    });
    let family = FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: Some(lease_state),
        budget: None,
        serve_pool: Some(pool),
        config,
        home: home.to_owned(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    });
    (family, lease, progress)
}

async fn database() -> anyhow::Result<RunDatabase> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    tokio::task::spawn_blocking(move || {
        let identity = schema_identity();
        let database = start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut client = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut client, "public")?.apply()?;
                Ok(())
            },
        )?;
        let mut client = connect_readwrite_without_grant(database.url())?;
        client.execute(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ($1, 1, 'fixture')",
            &[&TOKEN],
        )?;
        let epoch: i64 = client
            .query_one(
                "SELECT fencing_epoch FROM deployment_runtime WHERE deployment_token = $1",
                &[&TOKEN],
            )?
            .get(0);
        assert_eq!(epoch, 1);
        Ok(database)
    })
    .await?
}
