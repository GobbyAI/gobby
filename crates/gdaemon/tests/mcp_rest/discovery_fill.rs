//! The two callers of the tool embedding fill: the embed route and the tool search.

use super::discovery_vectors::{FOREIGN, LOCAL, Vectors, catalog, checkout};
use super::*;
use axum::{
    Json as AxumJson,
    extract::State,
    response::IntoResponse as _,
    routing::{get, post, put},
};
use gobby_core::family::config_channel;
use gobby_daemon::mcp::registry;
use gobby_daemon::serve::ToolEmbeddingFill;
use std::sync::{Mutex, atomic::AtomicBool};
use uuid::Uuid;

use crate::mcp_runtime::{ContextHandles, no_node_name};

/// Keeps the written points and searches them by the request's own filter.
#[derive(Default)]
struct Store {
    points: Mutex<BTreeMap<String, Value>>,
    down: AtomicBool,
    /// The embedding service refuses with this text in its body.
    refusal: Mutex<Option<&'static str>>,
}

impl Store {
    fn tools(&self) -> Vec<String> {
        self.points
            .lock()
            .expect("stored points")
            .values()
            .map(|point| {
                let name = point["payload"]["tool_name"].as_str();
                name.expect("a stored tool name").to_owned()
            })
            .collect()
    }
}

async fn write_points(
    State(store): State<Arc<Store>>,
    AxumJson(body): AxumJson<Value>,
) -> AxumJson<Value> {
    let mut points = store.points.lock().expect("stored points");
    for point in body["points"].as_array().expect("a point batch") {
        let id = point["id"].as_str().expect("a point ID").to_owned();
        points.insert(id, point.clone());
    }
    AxumJson(json!({"status": "ok", "result": {"status": "completed"}}))
}

/// The stored points among the requested IDs.
async fn read_points(
    State(store): State<Arc<Store>>,
    AxumJson(body): AxumJson<Value>,
) -> axum::response::Response {
    if store.down.load(Ordering::Relaxed) {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let points = store.points.lock().expect("stored points");
    let found: Vec<Value> = body["ids"]
        .as_array()
        .expect("the requested point IDs")
        .iter()
        .filter_map(|id| points.get(id.as_str().expect("a point ID")))
        .map(|point| json!({"id": point["id"], "vector": point["vector"]}))
        .collect();
    AxumJson(json!({"status": "ok", "result": found})).into_response()
}

async fn search_points(
    State(store): State<Arc<Store>>,
    AxumJson(body): AxumJson<Value>,
) -> axum::response::Response {
    if store.down.load(Ordering::Relaxed) {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let must = body["filter"]["must"].as_array().expect("a scoped search");
    let points = store.points.lock().expect("stored points");
    let hits: Vec<Value> = points
        .values()
        .filter(|point| {
            must.iter().all(|clause| {
                let key = clause["key"].as_str().expect("a filter key");
                let found = &point["payload"][key];
                match clause["match"]["any"].as_array() {
                    Some(any) => any.contains(found),
                    None => clause["match"]["value"] == *found,
                }
            })
        })
        .map(|point| json!({"id": point["id"], "score": 1.0, "payload": point["payload"]}))
        .collect();
    AxumJson(json!({"status": "ok", "result": hits})).into_response()
}

/// The discovery context with the fill beside it, as the serving owner installs both.
async fn world(hub: &Hub) -> anyhow::Result<(Vectors, Arc<Store>, FamilyContext)> {
    let store = Arc::new(Store::default());
    let app = Router::new()
        .route(
            "/v1/embeddings",
            post(|State(store): State<Arc<Store>>| async move {
                if let Some(detail) = *store.refusal.lock().expect("the refusal") {
                    let body = AxumJson(json!({"error": {"message": detail}}));
                    return (StatusCode::BAD_REQUEST, body).into_response();
                }
                AxumJson(json!({"data": [{"index": 0, "embedding": [1.0, 0.0, 0.0]}]}))
                    .into_response()
            }),
        )
        .route(
            "/collections/tool_embeddings",
            get(|| async {
                AxumJson(json!({"status": "ok", "result": {"config": {"params": {
                    "vectors": {"size": 3, "distance": "Cosine"}
                }}}}))
            }),
        )
        .route(
            "/collections/tool_embeddings/points",
            put(write_points).post(read_points),
        )
        .route(
            "/collections/tool_embeddings/points/delete",
            post(|| async { AxumJson(json!({"status": "ok", "result": {"status": "completed"}})) }),
        )
        .route(
            "/collections/tool_embeddings/points/search",
            post(search_points),
        )
        .with_state(Arc::clone(&store));
    let vectors = Vectors::serving(app, Arc::default(), Arc::default()).await?;
    let (epoch, mut extensions) = vectors.context_parts(hub).await?;
    let slot = extensions.get().expect("the serving slot");
    let (publisher, _config) = config_channel(epoch.clone());
    extensions.insert(ToolEmbeddingFill::new(
        Arc::clone(&hub.pool),
        slot,
        publisher,
        None,
    ));
    let mut handles = ContextHandles::new(None, epoch);
    handles.serve_pool = Some(Arc::clone(&hub.pool));
    let context = handles
        .install(extensions, GatewayMount::Native, no_node_name())
        .await;
    Ok((vectors, store, context))
}

/// One cached tool on a server the registry's own reader shows to `project`.
async fn cache_tool(hub: &Hub, project: &str, server: Uuid, name: &str) -> anyhow::Result<()> {
    let visible = registry::list_runtime(&hub.pool, project.parse()?, false).await?;
    anyhow::ensure!(
        visible.iter().any(|row| row.id == server),
        "the fixture server is not visible"
    );
    hub.pool
        .get()
        .await?
        .execute(
            "INSERT INTO tools (id, mcp_server_id, name, description) VALUES ($1, $2, $3, 'Inspect')",
            &[&Uuid::new_v4(), &server, &name],
        )
        .await?;
    Ok(())
}

fn embedded(server: &str) -> Reply {
    ok(json!({"success": true, "stats": {
        "embedded": 1, "skipped": 0, "failed": 0, "errors": [],
        "by_server": {server: {"embedded": 1, "skipped": 0, "failed": 0}}
    }}))
}

#[test]
fn embed_takes_the_project_of_cwd_and_refuses_an_agent() -> anyhow::Result<()> {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        catalog(&hub).await?;
        cache_tool(&hub, CALLER_PROJECT, LOCAL, "inspect").await?;
        cache_tool(&hub, OTHER_PROJECT, FOREIGN, "foreign").await?;
        let (_vectors, store, context) = world(&hub).await?;
        let fixture = Fixture::new(&hub).await;
        let active = fixture.discovery_door_with_context(Some(context));
        let (here, other) = (checkout(CALLER_PROJECT)?, checkout(OTHER_PROJECT)?);
        let here = Req::post(EMBED, &json!({"cwd": here.path()}));
        let elsewhere = Req::post(EMBED, &json!({"cwd": other.path()}));

        // As in Python, the route is outside an agent's capability matrix.
        let agent = send(&active, &Req::post(EMBED, &json!({})).agent()).await;
        assert_eq!(agent.status, 401, "{agent:?}");
        assert_eq!(agent.body["code"], "route_not_permitted", "{agent:?}");
        assert!(store.tools().is_empty());

        assert_eq!(send(&active, &here).await, embedded("shared"));
        assert_eq!(store.tools(), ["inspect"]);
        assert_eq!(send(&active, &elsewhere).await, embedded("private"));
        assert_eq!(store.tools().len(), 2);
        assert!(fixture.log.relays().is_empty());
        Ok(())
    })
}

#[test]
fn embed_tells_an_empty_project_from_an_unavailable_service() -> anyhow::Result<()> {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        catalog(&hub).await?;
        let (_vectors, store, context) = world(&hub).await?;
        let fixture = Fixture::new(&hub).await;
        let active = fixture.discovery_door_with_context(Some(context));
        let here = checkout(CALLER_PROJECT)?;
        let request = Req::post(EMBED, &json!({"cwd": here.path()}));

        assert_eq!(
            send(&active, &request).await,
            ok(json!({"success": true, "stats": {
                "embedded": 0, "skipped": 0, "failed": 0, "errors": [], "by_server": {}
            }}))
        );

        cache_tool(&hub, CALLER_PROJECT, LOCAL, "inspect").await?;
        store.down.store(true, Ordering::Relaxed);
        assert_eq!(
            send(&active, &request).await,
            ok(json!({"success": false, "error": "tool vector service is unavailable"}))
        );
        assert!(store.tools().is_empty());

        // A daemon whose memory family is not Native installs no fill.
        let bare = fixture.discovery_door();
        assert_eq!(
            send(&bare, &request).await,
            ok(json!({"success": false, "error": "Semantic search not configured"}))
        );
        assert!(fixture.log.relays().is_empty());
        Ok(())
    })
}

#[test]
fn embed_reports_a_refused_tool_without_the_service_detail() -> anyhow::Result<()> {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        catalog(&hub).await?;
        cache_tool(&hub, CALLER_PROJECT, LOCAL, "inspect").await?;
        let (_vectors, store, context) = world(&hub).await?;
        let fixture = Fixture::new(&hub).await;
        let active = fixture.discovery_door_with_context(Some(context));
        *store.refusal.lock().expect("the refusal") = Some("synthetic-upstream-detail");

        let here = checkout(CALLER_PROJECT)?;
        let refused = send(&active, &Req::post(EMBED, &json!({"cwd": here.path()}))).await;
        // The whole answer is compared, so the service's own text cannot be in it.
        assert_eq!(
            refused,
            ok(json!({"success": true, "stats": {
                "embedded": 0, "skipped": 0, "failed": 1,
                "errors": ["shared/inspect: embedding generation is unavailable"],
                "by_server": {"shared": {"embedded": 0, "skipped": 0, "failed": 1}}
            }}))
        );
        assert!(store.tools().is_empty());
        Ok(())
    })
}

#[test]
fn search_announces_the_fill_it_starts_and_finds_the_tools_afterwards() -> anyhow::Result<()> {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        catalog(&hub).await?;
        cache_tool(&hub, CALLER_PROJECT, LOCAL, "inspect").await?;
        let (_vectors, store, context) = world(&hub).await?;
        let fixture = Fixture::new(&hub).await;
        let active = fixture.discovery_door_with_context(Some(context));
        let search = Req::post(SEARCH, &json!({"query": "inspect"})).agent();

        assert_eq!(
            send(&active, &search).await,
            ok(json!({
                "success": true, "embeddings_generating": true, "query": "inspect",
                "results": [], "total_results": 0,
                "message": "Embeddings are being generated. Please retry in a few seconds."
            }))
        );

        // Nobody else asks for a fill, so the point comes from the search.
        tokio::time::timeout(Duration::from_secs(30), async {
            while store.tools().is_empty() {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await?;
        let found = send(&active, &search).await;
        assert_eq!(found.body["total_results"], 1, "{found:?}");
        assert_eq!(found.body["results"][0]["tool_name"], "inspect");
        assert!(found.body.get("embeddings_generating").is_none());
        assert!(fixture.log.relays().is_empty());
        Ok(())
    })
}
