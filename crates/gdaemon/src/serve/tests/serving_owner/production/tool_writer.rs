use std::{process::Command, time::Duration};

use gobby_core::{
    config::{EmbeddingConfig, QdrantConfig},
    embedding_generation::{
        CapturedEmbeddingConfig, EmbeddingGenerationError, EmbeddingGenerationSnapshot,
        EmbeddingGenerationState, ServingGeneration, SwitchJournal, SwitchPhase, serving_binding,
    },
    project_fence::{ProjectFenceError, ProjectWriteFence},
};

use super::{
    Arc, ConfigEpoch, EXTERNAL_TOOL, FsPath, MODEL, Pool, REVISION, Rows, Scenario,
    TOOL_COLLECTION, TcpListener, Uuid, Value, VectorFixture, config_channel, json, point_id,
    vector_app, with_hub,
};
use crate::serve::embedding_generation::tool_writer::write_cached_tool;

const STAGED_TOOLS: &str = "tool_embeddings@writer-fixture";

struct WriterFixture {
    rows: Rows,
    pool: Arc<Pool>,
    fence: ProjectWriteFence,
    serving: Arc<ServingGeneration>,
    vectors: Arc<VectorFixture>,
    vector_url: String,
    server: tokio::task::JoinHandle<()>,
}

impl WriterFixture {
    async fn start(pool: Arc<Pool>, instance: Uuid, journal: Option<SwitchJournal>) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let vector_url = format!("http://{}", listener.local_addr().unwrap());
        let config = EmbeddingConfig {
            api_base: format!("{vector_url}/v1"),
            model: MODEL.into(),
            api_key: None,
            query_prefix: None,
            timeout_seconds: 10,
        };
        let mut values = json!({
            "ai.embeddings.api_base": config.api_base,
            "ai.embeddings.model": MODEL,
            "ai.embeddings.dim": 3,
            "databases.qdrant.url": vector_url,
        });
        if let Some(journal) = journal {
            values["ai.embeddings.switch_run"] = json!(journal);
        }
        let (rows, watermark) = Rows::seed(&pool, &values).await;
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
        let lease = EmbeddingGenerationState::new(Arc::clone(&pool)).prepare_serving_lease(
            instance,
            &binding,
            Duration::from_secs(30),
            watermark,
        );
        lease
            .activate()
            .await
            .expect("fixture has an active serving lease");
        let (publisher, _config) = config_channel(ConfigEpoch {
            revision: REVISION,
            active_values: Arc::new(values.as_object().unwrap().clone()),
        });
        let vectors = Arc::new(VectorFixture::new(
            Scenario::DefaultProxy,
            Arc::clone(&pool),
            publisher,
            rows.deleted_tool.to_string(),
            Default::default(),
        ));
        let app = vector_app(&vectors);
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            rows,
            fence: ProjectWriteFence::new(Arc::clone(&pool)),
            pool,
            serving: Arc::new(ServingGeneration {
                binding,
                lease: Arc::new(lease),
            }),
            vectors,
            vector_url,
            server,
        }
    }

    async fn write(&self) -> anyhow::Result<()> {
        write_cached_tool(
            Arc::clone(&self.pool),
            Arc::clone(&self.serving),
            QdrantConfig {
                url: Some(self.vector_url.clone()),
                api_key: None,
            },
            self.rows.project,
            self.rows.tool,
        )
        .await
    }

    fn point(&self, collection: &str) -> Option<Value> {
        let id = point_id(&self.rows.server.to_string(), EXTERNAL_TOOL);
        self.vectors
            .points
            .lock()
            .unwrap()
            .get(collection)?
            .get(&id)
            .cloned()
    }
}

impl Drop for WriterFixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

const PYTHON_POINT: &str = r#"
import asyncio
import json
import sys
from types import SimpleNamespace
from unittest.mock import AsyncMock, Mock

from gobby.mcp_proxy.semantic_search import SemanticToolSearch

async def main():
    fixture = json.loads(sys.argv[1])
    vectors = SimpleNamespace(
        get_collection_dimension=AsyncMock(return_value=3),
        ensure_collection=AsyncMock(),
        upsert=AsyncMock(),
        delete=AsyncMock(),
    )
    search = SemanticToolSearch(Mock(), embedding_model=fixture.pop('model'),
                                embedding_dim=3, vector_store=vectors)
    search.embed_text = AsyncMock(return_value=[1.0, 0.0, 0.0])
    assert await search.embed_tool(**fixture)
    vectors.upsert.assert_awaited_once()
    point = vectors.upsert.await_args.kwargs
    print(json.dumps({'id': point['memory_id'], 'vector': point['embedding'],
                      'payload': point['payload']}))

asyncio.run(main())
"#;

fn python_point(rows: &Rows) -> Value {
    let fixture = json!({
        "model": MODEL,
        "tool_id": rows.tool,
        "name": EXTERNAL_TOOL,
        "description": "Find an item in the external cache",
        "input_schema": {"type": "object"},
        "server_name": "fixture-external-cache",
        "server_id": rows.server,
        "project_id": rows.project,
    });
    let repository = FsPath::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let home = tempfile::tempdir().expect("isolated Python state");
    let output = Command::new("uv")
        .args([
            "run",
            "--no-sync",
            "--offline",
            "python",
            "-c",
            PYTHON_POINT,
        ])
        .arg(fixture.to_string())
        .current_dir(&repository)
        .env("PYTHONPATH", repository.join("src"))
        .env("GOBBY_HOME", home.path())
        .env("GOBBY_TEST_PROTECT", "1")
        .output()
        .expect("run the Python embed_tool oracle");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("decode Python's stored point")
}

fn normalize_point(mut point: Value) -> Value {
    let timestamp = point["payload"]
        .as_object_mut()
        .expect("projected point payload")
        .remove("updated_at")
        .expect("projected point timestamp");
    let timestamp = chrono::DateTime::parse_from_rfc3339(timestamp.as_str().unwrap())
        .expect("point timestamp must be RFC 3339");
    assert_eq!(timestamp.offset().local_minus_utc(), 0);
    point
}

#[test]
fn dormant_writer_matches_python_tool_point() {
    with_hub(async |pool, instance| {
        let fixture = WriterFixture::start(pool, instance, None).await;
        let reference = normalize_point(python_point(&fixture.rows));
        let result = fixture.write().await;
        let stored = fixture.point(TOOL_COLLECTION).unwrap_or_else(|| {
            panic!("writer must store the Python-compatible point, got {result:?}")
        });
        result.expect("cached tool write succeeds");
        assert_eq!(normalize_point(stored), reference);
    });
}

#[test]
fn dormant_writer_dual_writes_armed_switch() {
    with_hub(async |pool, instance| {
        let journal = SwitchJournal {
            run_id: Uuid::new_v4().to_string(),
            catalog_key: "fixture-next-catalog".into(),
            target_dim: 3,
            target_model: MODEL.into(),
            target_query_prefix: None,
            target_api_base: None,
            provider: "fixture".into(),
            phase: SwitchPhase::Building,
            started_at: "2026-01-01T00:00:00Z".into(),
            updated_at: "2026-01-01T00:00:00Z".into(),
            old_catalog_id: None,
            old_dim: Some(3),
            old_physical_names: Default::default(),
            physical_names: [(TOOL_COLLECTION.into(), STAGED_TOOLS.into())].into(),
            caught_up_watermark: 0,
            error: None,
        };
        let fixture = WriterFixture::start(pool, instance, Some(journal)).await;
        let result = fixture.write().await;
        let primary = fixture.point(TOOL_COLLECTION);
        let staged = fixture.point(STAGED_TOOLS);
        assert!(
            primary.is_some() && staged.is_some(),
            "armed switch must write both tool collections, got {result:?}"
        );
        result.expect("dual write succeeds");
        assert_eq!(
            normalize_point(primary.unwrap()),
            normalize_point(staged.unwrap())
        );
    });
}

#[test]
fn dormant_writer_refuses_fenced_project() {
    with_hub(async |pool, instance| {
        // The exclusive holder and the writer's owned task need independent
        // fence sessions plus the pool's reserved ordinary connection.
        pool.grow_at_startup(3).expect("two fence admission slots");
        let fixture = WriterFixture::start(pool, instance, None).await;
        let result = fixture
            .fence
            .exclusive(
                fixture.rows.project,
                Duration::from_secs(5),
                fixture.write(),
            )
            .await
            .expect("hold the real project fence");
        let refusal = result.expect_err("active project fence must refuse the writer");
        assert!(
            matches!(
                refusal.downcast_ref::<ProjectFenceError>(),
                Some(ProjectFenceError::Busy)
            ),
            "writer must report the active project fence, got {refusal:?}"
        );
        assert!(fixture.vectors.points.lock().unwrap().is_empty());
        assert_eq!(fixture.vectors.writes.load(super::Ordering::Relaxed), 0);
    });
}

#[test]
fn dormant_writer_preserves_existing_point_when_embedding_fails() {
    with_hub(async |pool, instance| {
        let fixture = WriterFixture::start(pool, instance, None).await;
        fixture
            .write()
            .await
            .expect("write the original tool point");
        let original = fixture
            .point(TOOL_COLLECTION)
            .expect("read the original point from the vector fixture");
        let writes = fixture.vectors.writes.load(super::Ordering::Relaxed);

        fixture
            .vectors
            .fail_embedding
            .store(true, super::Ordering::Relaxed);
        let error = fixture
            .write()
            .await
            .expect_err("the replacement embedding request must fail");
        assert!(
            matches!(
                error.downcast_ref::<EmbeddingGenerationError>(),
                Some(EmbeddingGenerationError::Unavailable)
            ),
            "expected an embedding failure, got {error:?}"
        );
        assert_eq!(fixture.point(TOOL_COLLECTION), Some(original));
        assert_eq!(
            fixture.vectors.writes.load(super::Ordering::Relaxed),
            writes
        );
    });
}
