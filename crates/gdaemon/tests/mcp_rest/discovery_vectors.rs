use super::*;
use axum::{Json as AxumJson, routing::post};
use gobby_core::config::EmbeddingConfig;
use gobby_core::embedding_generation::{
    CapturedEmbeddingConfig, EmbeddingGenerationSnapshot, EmbeddingGenerationState,
    EmbeddingServingSlot, serving_binding,
};
use gobby_core::family::{ConfigEpoch, Extensions};
use gobby_core::project::GLOBAL_PROJECT_ID;
use std::sync::Mutex;
use std::time::Duration;
use uuid::Uuid;

use crate::mcp_runtime::{ContextHandles, no_node_name};

pub(crate) const LOCAL: Uuid = Uuid::from_u128(0x2751_4001);
const SHADOWED: Uuid = Uuid::from_u128(0x2751_4002);
pub(crate) const FOREIGN: Uuid = Uuid::from_u128(0x2751_4003);
pub(crate) const POINT: Uuid = Uuid::from_u128(0x2751_4004);

pub(crate) async fn catalog(hub: &Hub) -> anyhow::Result<()> {
    let global: Uuid = GLOBAL_PROJECT_ID.parse()?;
    let caller: Uuid = CALLER_PROJECT.parse()?;
    let other: Uuid = OTHER_PROJECT.parse()?;
    let client = hub.pool.get().await?;
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'Global') ON CONFLICT (id) DO NOTHING",
            &[&global],
        )
        .await?;
    for (id, project, name) in [
        (LOCAL, caller, "shared"),
        (SHADOWED, global, "shared"),
        (FOREIGN, other, "private"),
    ] {
        client
            .execute(
                "INSERT INTO mcp_servers (id, project_id, name, transport, command, enabled)
                 VALUES ($1, $2, $3, 'stdio', 'fixture-command', TRUE)",
                &[&id, &project, &name],
            )
            .await?;
    }
    Ok(())
}

/// Store one config row at the current revision and return that revision.
async fn store_config(hub: &Hub, key: &str, value: Value) -> anyhow::Result<i64> {
    let row = hub
        .pool
        .get()
        .await?
        .query_one(
            "INSERT INTO config_store (key, value, revision)
             SELECT $1, $2, revision FROM config_state WHERE id IS TRUE
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, revision = EXCLUDED.revision
             RETURNING revision",
            &[&key, &value.to_string()],
        )
        .await?;
    Ok(row.get(0))
}

pub(crate) struct Vectors {
    base: String,
    pub(crate) embeddings: Arc<Mutex<Vec<Value>>>,
    pub(crate) searches: Arc<Mutex<Vec<Value>>>,
    server: tokio::task::JoinHandle<()>,
}

impl Vectors {
    pub(crate) async fn new(hits: Vec<Value>) -> anyhow::Result<Self> {
        Self::with_search_delay(hits, Duration::ZERO).await
    }

    pub(crate) async fn with_search_delay(
        hits: Vec<Value>,
        delay: Duration,
    ) -> anyhow::Result<Self> {
        let embeddings = Arc::new(Mutex::new(Vec::new()));
        let observed_embeddings = Arc::clone(&embeddings);
        let searches = Arc::new(Mutex::new(Vec::new()));
        let observed = Arc::clone(&searches);
        let app = Router::new()
            .route(
                "/v1/embeddings",
                post(move |AxumJson(body): AxumJson<Value>| {
                    observed_embeddings
                        .lock()
                        .expect("observed embeddings")
                        .push(body);
                    async {
                        AxumJson(json!({"data": [{"index": 0, "embedding": [1.0, 0.0, 0.0]}]}))
                    }
                }),
            )
            .route(
                "/collections/tool_embeddings/points/search",
                post(move |AxumJson(body): AxumJson<Value>| {
                    let offset = body["offset"].as_u64().unwrap_or_default() as usize;
                    let limit = body["limit"].as_u64().expect("requested page size") as usize;
                    observed.lock().expect("observed searches").push(body);
                    let hits: Vec<_> = hits.iter().skip(offset).take(limit).cloned().collect();
                    async move {
                        if !delay.is_zero() {
                            tokio::time::sleep(delay).await;
                        }
                        AxumJson(json!({"result": hits, "status": "ok"}))
                    }
                }),
            );
        Self::serving(app, embeddings, searches).await
    }

    /// The same context over another vector service.
    pub(crate) async fn serving(
        app: Router,
        embeddings: Arc<Mutex<Vec<Value>>>,
        searches: Arc<Mutex<Vec<Value>>>,
    ) -> anyhow::Result<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("synthetic vector endpoint");
        });
        Ok(Self {
            base,
            embeddings,
            searches,
            server,
        })
    }

    pub(crate) async fn context_parts(
        &self,
        hub: &Hub,
    ) -> anyhow::Result<(ConfigEpoch, Extensions)> {
        for (key, value) in [
            ("ai.embeddings.api_base", json!(format!("{}/v1", self.base))),
            ("ai.embeddings.model", json!("discovery-fixture")),
            ("ai.embeddings.dim", json!(3)),
        ] {
            store_config(hub, key, value).await?;
        }
        let snapshot = EmbeddingGenerationSnapshot::read(&hub.pool).await?;
        let binding = serving_binding(
            &snapshot,
            CapturedEmbeddingConfig {
                config: EmbeddingConfig {
                    api_base: format!("{}/v1", self.base),
                    model: "discovery-fixture".into(),
                    api_key: None,
                    query_prefix: None,
                    timeout_seconds: 2,
                },
                dim: 3,
                revision: snapshot.revision,
            },
            0,
        )?;
        let lease = Arc::new(
            EmbeddingGenerationState::new(Arc::clone(&hub.pool)).prepare_serving_lease(
                Uuid::from_u128(0x2751_4005),
                &binding,
                Duration::from_secs(60),
                0,
            ),
        );
        lease.activate().await?;
        let slot = Arc::new(EmbeddingServingSlot::shared());
        let owner = slot.claim_owner()?;
        let capture = owner.begin_retarget(&binding)?;
        owner.publish_retarget(capture, binding, lease)?;

        let active_values = serde_json::Map::from_iter([
            ("databases.qdrant.url".into(), json!(self.base)),
            ("recommend_tools.enabled".into(), json!(true)),
        ]);
        let epoch = ConfigEpoch {
            revision: snapshot.revision,
            active_values: Arc::new(active_values),
        };
        let mut extensions = Extensions::new();
        extensions.insert_shared(slot);
        Ok((epoch, extensions))
    }

    async fn context(&self, hub: &Hub) -> anyhow::Result<FamilyContext> {
        let (epoch, extensions) = self.context_parts(hub).await?;
        let mut handles = ContextHandles::new(None, epoch);
        handles.serve_pool = Some(Arc::clone(&hub.pool));
        Ok(handles
            .install(extensions, GatewayMount::Native, no_node_name())
            .await)
    }
}

#[test]
fn discovery_pages_to_requested_count_on_search_and_semantic_recommend() -> anyhow::Result<()> {
    const TOP_K: usize = 101;
    let hub = Hub::start();
    hub.runtime.block_on(async {
        catalog(&hub).await?;
        let expected: Vec<_> = (0..TOP_K).map(|index| format!("inspect_{index}")).collect();
        let mut hits = vec![hit(FOREIGN, FOREIGN, "private", "foreign_tool", 0.99)];
        hits.extend(expected.iter().enumerate().map(|(index, tool)| {
            hit(
                Uuid::from_u128(0x2757_3100 + index as u128),
                LOCAL,
                "shared",
                tool,
                0.9 - index as f32 * 0.001,
            )
        }));
        let vectors = Vectors::new(hits).await?;
        let (epoch, extensions) = vectors.context_parts(&hub).await?;
        let fixture = Fixture::new(&hub).await;
        let home = tempfile::tempdir()?;

        for (override_size, page_size, offsets) in [
            (None, 100, &[0, 100][..]),
            (Some(40), 40, &[0, 40, 80][..]),
        ] {
            let mut epoch = epoch.clone();
            if let Some(size) = override_size {
                Arc::make_mut(&mut epoch.active_values)
                    .insert("mcp_discovery.vector_page_size".into(), json!(size));
            }
            let mut handles = ContextHandles::new(None, epoch);
            handles.serve_pool = Some(Arc::clone(&hub.pool));
            handles.home = home.path().to_owned();
            let context = handles
                .install(extensions.clone(), GatewayMount::Native, no_node_name())
                .await;
            let active = fixture.discovery_door_with_context(Some(context));
            for (path, payload, rows, name) in [
                (SEARCH, json!({"query": "inspect", "top_k": TOP_K}), "results", "tool_name"),
                (RECOMMEND, json!({"task_description": "inspect", "search_mode": "semantic", "top_k": TOP_K}), "recommendations", "tool"),
            ] {
                let response = send(&active, &Req::post(path, &payload).agent()).await;
                assert_eq!(response.status, 200);
                let tools: Vec<_> = response.body[rows]
                    .as_array()
                    .expect("discovery response contains results")
                    .iter()
                    .map(|row| row[name].as_str().expect("visible tool name"))
                    .collect();
                assert_eq!(tools.len(), TOP_K, "{path} must fill the requested result count");
                assert_eq!(tools, expected, "{path} must retain only visible hits in order");

                let searches = std::mem::take(&mut *vectors.searches.lock().expect("observed searches"));
                let pages: Vec<_> = searches.iter().map(|request| {
                    (
                        request["limit"].as_u64().expect("requested page limit"),
                        request["offset"].as_u64().unwrap_or_default(),
                    )
                }).collect();
                let expected_pages: Vec<_> = offsets.iter().map(|&offset| (page_size, offset)).collect();
                assert_eq!(pages, expected_pages, "{path} requested vector pages");
            }
        }
        assert!(fixture.log.relays().is_empty());
        Ok(())
    })
}

impl Drop for Vectors {
    fn drop(&mut self) {
        self.server.abort();
    }
}

pub(crate) fn hit(
    id: Uuid,
    server_id: Uuid,
    server_name: &str,
    tool_name: &str,
    score: f32,
) -> Value {
    json!({
        "id": id, "score": score,
        "payload": {"server_id": server_id, "server_name": server_name,
                    "tool_name": tool_name, "description": "Inspect a project"}
    })
}

pub(crate) fn checkout(project: &str) -> anyhow::Result<tempfile::TempDir> {
    let root = tempfile::tempdir()?;
    std::fs::create_dir(root.path().join(".gobby"))?;
    std::fs::write(
        root.path().join(".gobby/project.json"),
        json!({"id": project}).to_string(),
    )?;
    Ok(root)
}

#[test]
fn discovery_search_uses_the_project_of_cwd_and_rechecks_returned_scope() -> anyhow::Result<()> {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        catalog(&hub).await?;
        let vectors = Vectors::new(vec![
            hit(FOREIGN, FOREIGN, "private", "foreign_tool", 0.99),
            hit(SHADOWED, SHADOWED, "shared", "global_tool", 0.95),
            hit(POINT, LOCAL, "shared", "inspect", 0.81234),
            hit(LOCAL, LOCAL, "shared", "weak_match", 0.02),
        ])
        .await?;
        let fixture = Fixture::new(&hub).await;
        let active = fixture.discovery_door_with_context(Some(vectors.context(&hub).await?));
        let root = checkout(CALLER_PROJECT)?;
        let request = Req::post(
            SEARCH,
            &json!({
                "query": "inspect", "cwd": root.path(), "project_id": OTHER_PROJECT,
                "server": "shared", "top_k": 2, "min_similarity": 0.2
            }),
        )
        .agent();

        let response = send(&active, &request).await;
        assert_eq!(
            response,
            ok(json!({
                "success": true, "query": "inspect", "total_results": 1,
                "results": [{"tool_id": POINT, "server_name": "shared", "tool_name": "inspect",
                             "description": "Inspect a project", "similarity": 0.8123}]
            }))
        );
        let searches = std::mem::take(&mut *vectors.searches.lock().expect("observed searches"));
        assert_eq!(searches.len(), 1);
        assert_eq!(searches[0]["vector"], json!([1.0, 0.0, 0.0]));
        assert_eq!(searches[0]["limit"], 8);
        let must = searches[0]["filter"]["must"]
            .as_array()
            .expect("scoped Qdrant filter");
        assert!(must.contains(&json!({"key": "server_name", "match": {"value": "shared"}})));
        let ids = must
            .iter()
            .find(|clause| clause["key"] == "server_id")
            .and_then(|clause| clause["match"]["any"].as_array())
            .expect("visible server IDs");
        assert!(ids.contains(&json!(LOCAL)));
        assert!(!ids.contains(&json!(SHADOWED)));
        assert!(!ids.contains(&json!(FOREIGN)));

        // As in Python, the agent's cwd chooses the project.
        let other = checkout(OTHER_PROJECT)?;
        let elsewhere = json!({"query": "inspect", "cwd": other.path(), "server": "private"});
        let response = send(&active, &Req::post(SEARCH, &elsewhere).agent()).await;
        assert_eq!(response.body["total_results"], 1, "{response:?}");
        assert_eq!(response.body["results"][0]["tool_name"], "foreign_tool");
        assert!(fixture.log.relays().is_empty());
        Ok(())
    })
}

#[test]
fn discovery_recommends_semantic_matches_and_keeps_them_when_reranking_is_unavailable()
-> anyhow::Result<()> {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        catalog(&hub).await?;
        let vectors = Vectors::new(vec![hit(POINT, LOCAL, "shared", "inspect", 0.81234)]).await?;
        let fixture = Fixture::new(&hub).await;
        let active = fixture.discovery_door_with_context(Some(vectors.context(&hub).await?));
        let matches = json!([{"server": "shared", "tool": "inspect", "reason": "Inspect a project",
                              "similarity": 0.8123}]);

        for (mode, reply_mode) in [("semantic", "semantic"), ("hybrid", "hybrid_fallback")] {
            let request = Req::post(
                RECOMMEND,
                &json!({
                    "task_description": "inspect", "search_mode": mode, "top_k": 1
                }),
            )
            .agent();
            assert_eq!(
                send(&active, &request).await,
                ok(json!({
                    "success": true, "task": "inspect", "search_mode": reply_mode,
                    "recommendation": matches, "recommendations": matches, "total_results": 1
                }))
            );
        }

        let default_llm = Req::post(RECOMMEND, &json!({"task_description": "inspect"})).agent();
        let reply = send(&active, &default_llm).await;
        assert_eq!(reply.status, 200);
        assert_eq!(reply.body["success"], false);
        assert_eq!(reply.body["task"], "inspect");
        assert_eq!(vectors.searches.lock().expect("observed searches").len(), 2);
        assert!(fixture.log.relays().is_empty());
        Ok(())
    })
}

#[test]
fn discovery_returns_an_empty_read_without_promising_a_fill() -> anyhow::Result<()> {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        catalog(&hub).await?;
        let vectors = Vectors::new(Vec::new()).await?;
        let fixture = Fixture::new(&hub).await;
        let active = fixture.discovery_door_with_context(Some(vectors.context(&hub).await?));

        let request = Req::post(SEARCH, &json!({"query": "missing tool"})).agent();
        assert_eq!(
            send(&active, &request).await,
            ok(json!({
                "success": true, "query": "missing tool", "results": [], "total_results": 0
            }))
        );
        assert!(fixture.log.relays().is_empty());
        Ok(())
    })
}

#[test]
fn discovery_search_outlives_config_writes_until_the_model_changes() -> anyhow::Result<()> {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        catalog(&hub).await?;
        let vectors = Vectors::new(vec![hit(POINT, LOCAL, "shared", "inspect", 0.8)]).await?;
        let (epoch, extensions) = vectors.context_parts(&hub).await?;
        let fixture = Fixture::new(&hub).await;
        let home = tempfile::tempdir()?;
        let search = Req::post(SEARCH, &json!({"query": "inspect"})).agent();
        for (key, value, found) in [
            ("logging.level", "debug", 1),
            ("ai.embeddings.model", "fixture-next-model", 0),
        ] {
            hub.pool
                .get()
                .await?
                .execute(
                    "UPDATE config_state SET revision = revision + 1 WHERE id IS TRUE",
                    &[],
                )
                .await?;
            let mut epoch = epoch.clone();
            epoch.revision = store_config(&hub, key, json!(value)).await?;
            let mut handles = ContextHandles::new(None, epoch);
            handles.serve_pool = Some(Arc::clone(&hub.pool));
            handles.home = home.path().to_owned();
            let context = handles
                .install(extensions.clone(), GatewayMount::Native, no_node_name())
                .await;
            let active = fixture.discovery_door_with_context(Some(context));
            let matches = send(&active, &search).await;
            assert_eq!(matches.status, 200);
            assert_eq!(matches.body["total_results"], found, "{key}");
        }
        assert_eq!(vectors.searches.lock().expect("observed searches").len(), 1);
        assert!(fixture.log.relays().is_empty());
        Ok(())
    })
}

#[test]
fn discovery_searches_and_falls_back_without_a_classifier() -> anyhow::Result<()> {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        catalog(&hub).await?;
        let vectors = Vectors::new(vec![hit(POINT, LOCAL, "shared", "inspect", 0.8)]).await?;
        let (epoch, extensions) = vectors.context_parts(&hub).await?;
        let fixture = Fixture::new(&hub).await;
        let home = tempfile::tempdir()?;
        let search = Req::post(SEARCH, &json!({"query": "inspect"})).agent();
        let request = Req::post(
            RECOMMEND,
            &json!({"task_description": "inspect", "search_mode": "hybrid"}),
        )
        .agent();
        for mode in ["shadow", "enforce"] {
            let mut epoch = epoch.clone();
            Arc::make_mut(&mut epoch.active_values)
                .insert("ai.decisions.tool_rerank.mode".into(), json!(mode));
            let mut handles = ContextHandles::new(None, epoch);
            handles.serve_pool = Some(Arc::clone(&hub.pool));
            handles.home = home.path().to_owned();
            let context = handles
                .install(extensions.clone(), GatewayMount::Native, no_node_name())
                .await;
            let active = fixture.discovery_door_with_context(Some(context));
            let matches = send(&active, &search).await;
            assert_eq!(matches.status, 200);
            assert_eq!(matches.body["results"][0]["tool_name"], "inspect", "{mode}");
            let fallback = send(&active, &request).await;
            assert_eq!(fallback.status, 200);
            assert_eq!(fallback.body["search_mode"], "hybrid_fallback", "{mode}");
            assert_eq!(
                fallback.body["recommendations"][0]["tool"], "inspect",
                "{mode}"
            );
        }
        assert_eq!(
            vectors
                .embeddings
                .lock()
                .expect("observed embeddings")
                .len(),
            4
        );
        assert_eq!(vectors.searches.lock().expect("observed searches").len(), 4);
        assert!(fixture.log.relays().is_empty());
        Ok(())
    })
}
