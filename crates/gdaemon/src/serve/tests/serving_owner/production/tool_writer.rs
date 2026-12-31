use std::{process::Command, time::Duration};

use gobby_core::{
    config::{EmbeddingConfig, QdrantConfig},
    embedding_generation::{
        CapturedEmbeddingConfig, EmbeddingGenerationError, EmbeddingGenerationSnapshot,
        EmbeddingGenerationState, ServingGeneration, SwitchPhase, serving_binding,
    },
    project_fence::{ProjectFenceError, ProjectWriteFence},
};

use super::{
    Arc, ConfigEpoch, EXTERNAL_TOOL, FsPath, MODEL, Pool, REVISION, Rows, STAGED_TOOLS, Scenario,
    TOOL_COLLECTION, TcpListener, Uuid, Value, VectorFixture, config_channel, json, point_id,
    store_switch_journal, switch_journal, vector_app, with_hub, write_config,
};
use crate::serve::embedding_generation::tool_writer::write_cached_tool;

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
    async fn start(pool: Arc<Pool>, instance: Uuid) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let vector_url = format!("http://{}", listener.local_addr().unwrap());
        let config = EmbeddingConfig {
            api_base: format!("{vector_url}/v1"),
            model: MODEL.into(),
            api_key: None,
            query_prefix: None,
            timeout_seconds: 10,
        };
        let values = json!({
            "ai.embeddings.api_base": config.api_base,
            "ai.embeddings.model": MODEL,
            "ai.embeddings.dim": 3,
            "databases.qdrant.url": vector_url,
        });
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

    async fn describe(&self, description: &str) {
        let changed = self
            .pool
            .get()
            .await
            .unwrap()
            .execute(
                "UPDATE tools SET description = $1 WHERE id = $2",
                &[&description, &self.rows.tool],
            )
            .await
            .unwrap();
        assert_eq!(changed, 1);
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
        let fixture = WriterFixture::start(pool, instance).await;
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
        let fixture = WriterFixture::start(pool, instance).await;
        let journal = switch_journal(SwitchPhase::Building, MODEL, 3);
        store_switch_journal(&fixture.pool, Some(&journal)).await;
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
fn dormant_writer_keeps_serving_current_during_a_switch_to_another_model() {
    with_hub(async |pool, instance| {
        let fixture = WriterFixture::start(pool, instance).await;
        let mut journal = switch_journal(SwitchPhase::Staging, "fixture-next-model", 8);
        for phase in [
            SwitchPhase::Staging,
            SwitchPhase::Building,
            SwitchPhase::Flipping,
            SwitchPhase::Aborted,
        ] {
            journal.phase = phase;
            store_switch_journal(&fixture.pool, Some(&journal)).await;
            let description = format!("Changed while the switch is {phase:?}");
            fixture.describe(&description).await;
            let before = fixture.point(TOOL_COLLECTION);

            let result = fixture.write().await;

            let serving = fixture.point(TOOL_COLLECTION);
            if phase == SwitchPhase::Flipping {
                let refusal = result.expect_err("a flipping switch must refuse the writer");
                assert!(
                    refusal
                        .to_string()
                        .contains("different embedding configuration"),
                    "{refusal:?}"
                );
                assert!(before.is_some(), "the serving point must exist by then");
                assert_eq!(serving, before);
            } else {
                result.unwrap_or_else(|error| panic!("{phase:?}: {error:?}"));
                let serving = serving.expect("the serving collection has the tool");
                assert_eq!(serving["payload"]["description"], json!(description));
            }
            assert_eq!(
                fixture.point(STAGED_TOOLS),
                None,
                "{phase:?}: the staged collection takes no vector of the serving model"
            );
        }
    });
}

#[test]
fn dormant_writer_refuses_a_binding_whose_model_changed() {
    with_hub(async |pool, instance| {
        let fixture = WriterFixture::start(pool, instance).await;
        write_config(
            &fixture.pool,
            "ai.embeddings.model",
            json!("fixture-next-model"),
        )
        .await;
        let refusal = fixture
            .write()
            .await
            .expect_err("another configured model must refuse the writer");
        assert!(
            matches!(
                refusal.downcast_ref::<EmbeddingGenerationError>(),
                Some(EmbeddingGenerationError::StaleRetarget)
            ),
            "{refusal:?}"
        );
        assert!(fixture.vectors.points.lock().unwrap().is_empty());
    });
}

#[test]
fn dormant_writer_refuses_fenced_project() {
    with_hub(async |pool, instance| {
        // The exclusive holder and the writer's owned task need independent
        // fence sessions plus the pool's reserved ordinary connection.
        pool.grow_at_startup(3).expect("two fence admission slots");
        let fixture = WriterFixture::start(pool, instance).await;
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
        let fixture = WriterFixture::start(pool, instance).await;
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
