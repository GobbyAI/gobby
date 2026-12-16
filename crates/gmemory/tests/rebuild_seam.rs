//! Memory projection rebuild and graph promotion against isolated stores.

use std::{
    collections::BTreeMap,
    io,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::{get, post, put},
};
use gobby_core::{
    config::{EmbeddingConfig, FalkorConfig, QdrantConfig},
    embedding_generation::{CollectionRebuildSeam, EmbeddingGenerationError},
    falkor::{GraphClient, Row},
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    schema::{SchemaRunner, schema_identity},
};
use gobby_memory::rebuild_seam::MemoryCollectionRebuild;
use gobby_test_support::{
    database::{RunDatabase, start_migrated_run_database},
    hub_guard::{check_test_hub, database_url_for_tests},
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    task::{JoinHandle, JoinSet},
};

const FIXTURE: &str = include_str!("fixtures/mem2/rebuild_seam.json");

fn seam(fixture: &Fixture, graph: Option<(&FalkorConfig, &str)>) -> MemoryCollectionRebuild {
    let qdrant = QdrantConfig {
        url: Some(fixture.base.clone()),
        api_key: None,
    };
    let graph = graph.map(|(config, name)| (config.clone(), name.to_owned()));
    let dimension = fixture.expected["target_dim"]
        .as_u64()
        .and_then(|dim| u32::try_from(dim).ok())
        .expect("target dimension");
    MemoryCollectionRebuild::new(Arc::clone(&fixture.pool), qdrant, graph, dimension)
        .expect("construct memory collection seam")
}

#[derive(Default)]
struct VectorState {
    collections: BTreeMap<String, BTreeMap<String, Value>>,
    embedded: Vec<String>,
    wrong_dimension: bool,
}

type VectorStateHandle = Arc<Mutex<VectorState>>;

struct Fixture {
    database: RunDatabase,
    pool: Arc<Pool>,
    expected: Value,
    base: String,
    state: VectorStateHandle,
    server: JoinHandle<()>,
}

impl Fixture {
    async fn new() -> Self {
        let database = tokio::task::spawn_blocking(|| {
            let url = database_url_for_tests().expect("set isolated test hub URL");
            let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)
                .expect("connect to isolated test hub");
            let identity = schema_identity();
            start_migrated_run_database(
                &guard,
                identity.runner_protocol_version,
                &identity.root_hash,
                |url| {
                    let mut connection = connect_readwrite_without_grant(url)?;
                    SchemaRunner::new(&mut connection, "public")?.apply()?;
                    Ok(())
                },
            )
            .expect("clone migrated memory database")
        })
        .await
        .expect("join database fixture");
        let pool = Arc::new(
            Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 4,
                    application_name: "gobby-gdaemon-memory-rebuild-seam-test".into(),
                    acquire_timeout: Duration::from_secs(2),
                },
            )
            .expect("build isolated pool"),
        );
        let expected: Value = serde_json::from_str(FIXTURE).expect("load rebuild fixture");
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind private fixtures");
        let base = format!("http://{}", listener.local_addr().expect("fixture address"));
        let state = VectorStateHandle::default();
        let app = Router::new()
            .route("/v1/embeddings", post(embedding))
            .route(
                "/collections/{collection}",
                get(|| async {
                    Json(json!({"status": "ok", "result": {"config": {"params": {
                        "vectors": {"size": 3, "distance": "Cosine"}
                    }}}}))
                }),
            )
            .route("/collections/{collection}/points", put(upsert))
            .route("/collections/{collection}/points/delete", post(delete))
            .with_state(Arc::clone(&state));
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("serve private fixtures");
        });
        let fixture = Self {
            database,
            pool,
            expected,
            base,
            state,
            server,
        };
        let connection = fixture.pool.get().await.expect("fixture connection");
        for key in ["project", "fenced_project"] {
            connection
                .execute(
                    "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $2)",
                    &[&fixture.text(key), &key],
                )
                .await
                .expect("seed project");
        }
        drop(connection);
        fixture
    }

    fn text(&self, key: &str) -> &str {
        self.expected[key].as_str().expect("string fixture value")
    }

    fn config(&self) -> EmbeddingConfig {
        EmbeddingConfig {
            api_base: format!("{}/v1", self.base),
            model: "fixture-target".into(),
            api_key: None,
            query_prefix: None,
            timeout_seconds: 5,
        }
    }

    async fn seed_memory(&self, id: &str, content: &str) {
        self.pool
            .get()
            .await
            .expect("fixture connection")
            .execute(
                "INSERT INTO memories (id, project_id, content, memory_type, source_type, tags) \
             VALUES ($1::text::uuid, $2::text::uuid, $3, 'fact', 'manual', '[\"switch\"]')",
                &[&id, &self.text("project"), &content],
            )
            .await
            .expect("seed authoritative memory");
    }

    fn point(&self, id: &str, vector: &str) -> Value {
        json!({"id": id, "vector": self.expected[vector], "payload": self.expected["payload"]})
    }

    fn put_fixture_point(&self, collection: &str, point: Value) {
        let id = point["id"].as_str().expect("point ID").to_owned();
        self.state
            .lock()
            .expect("vector fixture lock")
            .collections
            .entry(collection.to_owned())
            .or_default()
            .insert(id, point);
    }

    fn points(&self, collection: &str) -> BTreeMap<String, Value> {
        self.state
            .lock()
            .expect("vector fixture lock")
            .collections
            .get(collection)
            .cloned()
            .unwrap_or_default()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn embedding(State(state): State<VectorStateHandle>, Json(body): Json<Value>) -> Json<Value> {
    let mut state = state.lock().expect("vector fixture lock");
    let input = body["input"]
        .as_array()
        .cloned()
        .unwrap_or_else(|| vec![body["input"].clone()]);
    let wrong_dimension = state.wrong_dimension;
    let data: Vec<_> = input
        .iter()
        .enumerate()
        .map(|(index, input)| {
            let text = input.as_str().expect("embedding input");
            state.embedded.push(text.to_owned());
            let embedding = if wrong_dimension {
                json!([1.0, 0.0])
            } else if text == "current authoritative content" {
                json!([0.0, 1.0, 0.0])
            } else {
                json!([1.0, 0.0, 0.0])
            };
            json!({"index": index, "embedding": embedding})
        })
        .collect();
    Json(json!({"data": data}))
}

async fn upsert(
    Path(collection): Path<String>,
    State(state): State<VectorStateHandle>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let mut state = state.lock().expect("vector fixture lock");
    let points = state.collections.entry(collection).or_default();
    for point in body["points"].as_array().expect("upsert points") {
        points.insert(
            point["id"].as_str().expect("upsert ID").to_owned(),
            point.clone(),
        );
    }
    Json(json!({"status": "ok", "result": {"status": "completed"}}))
}

async fn delete(
    Path(collection): Path<String>,
    State(state): State<VectorStateHandle>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let mut state = state.lock().expect("vector fixture lock");
    let points = state.collections.entry(collection).or_default();
    for id in body["points"].as_array().expect("delete IDs") {
        points.remove(id.as_str().expect("delete ID"));
    }
    Json(json!({"status": "ok", "result": {"status": "completed"}}))
}

#[tokio::test]
async fn rebuild_and_replay_match_python() {
    let fixture = Fixture::new().await;
    let (source, target) = (fixture.text("source"), fixture.text("target"));
    let (initial, new) = (fixture.text("initial"), fixture.text("new"));
    let config = fixture.config();
    let seam = seam(&fixture, None);
    fixture
        .seed_memory(initial, "initial authoritative content")
        .await;
    fixture.put_fixture_point(source, fixture.point(initial, "old_vector"));
    let original_source = fixture.points(source);

    seam.rebuild(target, &config)
        .await
        .expect("build inactive memory collection");
    assert_eq!(
        fixture.points(target),
        BTreeMap::from([(initial.to_owned(), fixture.point(initial, "vector"))]),
        "rebuild must write the authoritative point to the inactive physical collection"
    );

    fixture
        .seed_memory(new, "current authoritative content")
        .await;
    fixture.put_fixture_point(source, fixture.point(new, "old_vector"));
    fixture.put_fixture_point(target, fixture.point(new, "vector"));
    seam.project_change(new, target, &config)
        .await
        .expect("replay newly dual-written memory");
    assert_eq!(
        fixture.points(target)[new],
        fixture.point(new, "replay_vector"),
        "replay rereads current content"
    );
    fixture
        .pool
        .get()
        .await
        .expect("fixture connection")
        .execute(
            "DELETE FROM memories WHERE id = $1::text::uuid",
            &[&initial],
        )
        .await
        .expect("remove authoritative row for keyless tombstone");
    seam.project_change(initial, target, &config)
        .await
        .expect("replay keyless tombstone");
    assert_eq!(
        fixture.points(target),
        BTreeMap::from([(new.to_owned(), fixture.point(new, "replay_vector"))])
    );
    let mut expected_source = original_source;
    expected_source.insert(new.to_owned(), fixture.point(new, "old_vector"));
    assert_eq!(
        fixture.points(source),
        expected_source,
        "seam must leave serving collection alone"
    );
}

#[derive(Clone, Copy)]
enum PromotionStep {
    DropIndex,
    CopyStaged,
    RemoveOld,
    DiscardStaged,
}

impl PromotionStep {
    fn matches(self, command: &str) -> bool {
        let command = command.replace("N.", "").replace("E.", "");
        match self {
            Self::DropIndex => command.contains("DROP VECTOR INDEX"),
            Self::CopyStaged => command.contains("SET EMBEDDING = EMBEDDING_NEXT"),
            Self::RemoveOld => command.contains("SET EMBEDDING = NULL"),
            Self::DiscardStaged => command.contains("SET EMBEDDING_NEXT = NULL"),
        }
    }
}

/// Preserve RESP frame boundaries so a single acknowledged operation can lose its reply.
async fn resp_frame(reader: &mut (impl AsyncBufRead + Unpin)) -> io::Result<Vec<u8>> {
    let mut frame = Vec::new();
    let mut remaining = 1;
    while remaining > 0 {
        let start = frame.len();
        if reader.read_until(b'\n', &mut frame).await? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        remaining -= 1;
        if matches!(frame[start], b'*' | b'$') {
            let size = std::str::from_utf8(&frame[start + 1..])
                .ok()
                .and_then(|line| line.trim_end().parse::<i32>().ok());
            let size = size.ok_or(io::ErrorKind::InvalidData)?;
            if size > 0 && frame[start] == b'*' {
                remaining += size;
            } else if size >= 0 && frame[start] == b'$' {
                let end = frame.len()
                    + usize::try_from(size).map_err(|_| io::ErrorKind::InvalidData)?
                    + 2;
                let body = frame.len();
                frame.resize(end, 0);
                reader.read_exact(&mut frame[body..]).await?;
            }
        }
    }
    Ok(frame)
}

async fn proxy_connection(
    client: TcpStream,
    upstream: u16,
    fault: Arc<Mutex<Option<PromotionStep>>>,
) -> io::Result<()> {
    let (incoming, mut outgoing) = client.into_split();
    let (reply, mut send) = TcpStream::connect(("127.0.0.1", upstream))
        .await?
        .into_split();
    let mut incoming = BufReader::new(incoming);
    let mut reply = BufReader::new(reply);
    loop {
        let request = resp_frame(&mut incoming).await?;
        send.write_all(&request).await?;
        let response = resp_frame(&mut reply).await?;
        let inject = {
            let mut fault = fault.lock().expect("promotion fault lock");
            if response[0] != b'-'
                && fault.is_some_and(|step| {
                    step.matches(&String::from_utf8_lossy(&request).to_ascii_uppercase())
                })
            {
                fault.take();
                true
            } else {
                false
            }
        };
        if inject {
            outgoing
                .write_all(b"-ERR fixture lost successful graph operation reply\r\n")
                .await?;
        } else {
            outgoing.write_all(&response).await?;
        }
    }
}

struct GraphFixture {
    client: GraphClient,
    config: FalkorConfig,
    name: String,
    fault: Arc<Mutex<Option<PromotionStep>>>,
    proxy: JoinHandle<()>,
}

impl GraphFixture {
    async fn new(fixture: &Fixture) -> Self {
        let host = std::env::var("GOBBY_TEST_FALKOR_HOST").expect("set isolated graph host");
        let port = std::env::var("GOBBY_TEST_FALKOR_PORT")
            .expect("set isolated graph port")
            .parse()
            .expect("valid graph port");
        assert_eq!((host.as_str(), port), ("127.0.0.1", 26379));
        let password =
            std::env::var("GOBBY_TEST_FALKOR_PASSWORD").expect("set isolated graph credential");
        let name = format!(
            "mem2_seam_{}",
            fixture.database.name().expect("isolated database name")
        );
        let mut config = FalkorConfig {
            host,
            port,
            password: Some(password),
        };
        let client = GraphClient::from_config(&config, &name).expect("connect isolated graph");
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind private graph proxy");
        config.port = listener.local_addr().expect("graph proxy address").port();
        let fault = Arc::new(Mutex::new(None));
        let proxy_fault = Arc::clone(&fault);
        let proxy = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let (client, _) = accepted.expect("accept graph connection");
                        connections.spawn(proxy_connection(client, port, Arc::clone(&proxy_fault)));
                    }
                    _ = connections.join_next(), if !connections.is_empty() => {}
                }
            }
        });
        Self {
            client,
            config,
            name,
            fault,
            proxy,
        }
    }

    fn query(&mut self, cypher: &str, params: &Value) -> Vec<Row> {
        self.client
            .query(
                cypher,
                Some(
                    params
                        .as_object()
                        .expect("Cypher parameters")
                        .iter()
                        .map(|(key, value)| (key.clone(), value.to_string()))
                        .collect(),
                ),
            )
            .expect("query isolated graph")
    }

    fn seed(&mut self, key: &str, project: &str) {
        self.query("CREATE (e:_Entity {entity_key: $key, name: $key, project_id: $project, entity_type: 'Concept'}) \
                    SET e.embedding = vecf32([0.0, 1.0]), e.embedding_dim = 2", &json!({"key": key, "project": project}));
    }

    fn dimensions(&mut self, key: &str) -> (Value, Value) {
        let rows = self.query("MATCH (e:_Entity {entity_key: $key}) RETURN e.embedding_dim AS active, e.embedding_next_dim AS staged", &json!({"key": key}));
        (rows[0]["active"].clone(), rows[0]["staged"].clone())
    }

    fn index_dimensions(&mut self) -> Vec<Value> {
        self.query("CALL db.indexes() YIELD label, types, options, entitytype WHERE label = '_Entity' AND entitytype = 'NODE' AND 'VECTOR' IN types.embedding RETURN options.embedding.dimension AS dim", &json!({}))
            .into_iter().map(|row| row["dim"].clone()).collect()
    }

    fn active_vector(&mut self, key: &str) -> Value {
        self.query(
            "MATCH (e:_Entity {entity_key: $key}) RETURN e.embedding AS vector",
            &json!({"key": key}),
        )[0]["vector"]
            .clone()
    }

    async fn check_proxy(&self) {
        let config = self.config.clone();
        let name = self.name.clone();
        tokio::task::spawn_blocking(move || {
            let mut client =
                GraphClient::from_config(&config, &name).expect("connect via graph proxy");
            let rows = client
                .query("MATCH (e:_Entity) RETURN count(e) AS seeded", None)
                .expect("query via graph proxy");
            assert_eq!(rows[0]["seeded"], json!(2));
        })
        .await
        .expect("join graph proxy check");
    }
}

impl Drop for GraphFixture {
    fn drop(&mut self) {
        self.proxy.abort();
        if self.client.delete_graph().is_err() {
            eprintln!("could not delete private rebuild graph during cleanup");
        }
    }
}

#[tokio::test]
async fn entity_stage_promote_discard_recover() {
    let fixture = Fixture::new().await;
    let mut graph = GraphFixture::new(&fixture).await;
    graph.seed("allowed", fixture.text("project"));
    graph.seed("fenced", fixture.text("fenced_project"));
    graph.query("CREATE VECTOR INDEX FOR (e:_Entity) ON (e.embedding) OPTIONS {dimension: 2, similarityFunction: 'cosine'}", &json!({}));
    graph.check_proxy().await;
    let seam = seam(&fixture, Some((&graph.config, &graph.name)));
    let target = fixture.text("target");
    let config = fixture.config();
    let dim = fixture.expected["target_dim"].clone();
    fixture
        .state
        .lock()
        .expect("vector fixture lock")
        .wrong_dimension = true;
    let result: Result<(), EmbeddingGenerationError> = seam.rebuild(target, &config).await;
    assert!(
        matches!(result, Err(EmbeddingGenerationError::InvalidSnapshot)),
        "wrong-dimension graph staging must refuse the target vector: {result:?}"
    );
    assert_eq!(graph.dimensions("allowed"), (json!(2), Value::Null));
    fixture
        .state
        .lock()
        .expect("vector fixture lock")
        .wrong_dimension = false;

    graph.seed("global", "00000000-0000-0000-0000-000000000002");
    graph.query(
        "MATCH (n:_Entity {entity_key: 'global'}) SET n.is_global = true",
        &json!({}),
    );

    let connection = fixture.pool.get().await.expect("fence fixture connection");
    let global_key = "gobby:project-write-fence:v1:global";
    connection
        .query(
            "SELECT pg_advisory_lock(hashtextextended($1, 0))",
            &[&global_key],
        )
        .await
        .expect("hold global purge gate");
    assert!(
        matches!(
            seam.rebuild(target, &config).await,
            Err(EmbeddingGenerationError::Unavailable)
        ),
        "global graph staging must fail closed when the global purge gate is held"
    );
    assert_eq!(graph.dimensions("global"), (json!(2), Value::Null));
    connection
        .query(
            "SELECT pg_advisory_unlock(hashtextextended($1, 0))",
            &[&global_key],
        )
        .await
        .expect("release global purge gate");
    let fence_key = format!(
        "gobby:project-write-fence:v1:project:{}",
        fixture.text("fenced_project")
    );
    connection
        .query(
            "SELECT pg_advisory_lock(hashtextextended($1, 0))",
            &[&fence_key],
        )
        .await
        .expect("hold only target project gate");
    seam.rebuild(target, &config)
        .await
        .expect("stage unfenced graph vectors");
    assert_eq!(graph.dimensions("allowed"), (json!(2), dim.clone()));
    assert_eq!(graph.dimensions("fenced"), (json!(2), Value::Null));
    assert_eq!(graph.dimensions("global"), (json!(2), dim.clone()));
    fixture
        .state
        .lock()
        .expect("vector fixture lock")
        .embedded
        .clear();
    seam.rebuild(target, &config)
        .await
        .expect("resume without replacing matching staged vector");
    assert!(
        !fixture
            .state
            .lock()
            .expect("vector fixture lock")
            .embedded
            .iter()
            .any(|input| input == "allowed")
    );
    connection
        .query(
            "SELECT pg_advisory_unlock(hashtextextended($1, 0))",
            &[&fence_key],
        )
        .await
        .expect("release target project gate");
    drop(connection);

    for (iteration, step) in [
        PromotionStep::DropIndex,
        PromotionStep::CopyStaged,
        PromotionStep::RemoveOld,
        PromotionStep::DiscardStaged,
    ]
    .into_iter()
    .enumerate()
    {
        if iteration > 0 {
            graph.query(
                "DROP VECTOR INDEX FOR (n:_Entity) ON (n.embedding)",
                &json!({}),
            );
            graph.query("MATCH (n:_Entity {entity_key: 'allowed'}) SET n.embedding = vecf32([0.0, 1.0]), n.embedding_dim = 2, n.embedding_next = vecf32([1.0, 0.0, 0.0]), n.embedding_next_dim = 3", &json!({}));
            graph.query("CREATE VECTOR INDEX FOR (n:_Entity) ON (n.embedding) OPTIONS {dimension: 2, similarityFunction: 'cosine'}", &json!({}));
        }
        graph.query("MATCH (n:_Entity {entity_key: 'fenced'}) SET n.embedding = vecf32([0.0, 1.0]), n.embedding_dim = 2, n.embedding_next = vecf32([0.0, 1.0]), n.embedding_next_dim = 2", &json!({}));
        *graph.fault.lock().expect("promotion fault lock") = Some(step);
        assert!(
            seam.promote(&config).await.is_err(),
            "substantive failure at promotion step {iteration} must prevent completion"
        );
        assert!(
            graph.fault.lock().expect("promotion fault lock").is_none(),
            "fault must be observed at step {iteration}"
        );
        seam.promote(&config)
            .await
            .unwrap_or_else(|error| panic!("retry promotion after step {iteration}: {error:?}"));
        assert_eq!(
            graph.index_dimensions(),
            vec![dim.clone()],
            "one target index after retry"
        );
        assert_eq!(graph.dimensions("allowed"), (dim.clone(), Value::Null));
        assert_eq!(graph.dimensions("fenced"), (Value::Null, Value::Null));
        assert_eq!(graph.active_vector("allowed"), fixture.expected["vector"]);
    }
    seam.promote(&config)
        .await
        .expect("retry after promotion already copied values");
    assert_eq!(graph.dimensions("allowed"), (dim.clone(), Value::Null));
    assert_eq!(graph.dimensions("fenced"), (Value::Null, Value::Null));
    seam.rebuild(target, &config)
        .await
        .expect("stage another generation");
    seam.discard().await.expect("discard staged values only");
    assert_eq!(graph.dimensions("allowed"), (dim, Value::Null));
    assert_eq!(graph.dimensions("fenced"), (Value::Null, Value::Null));
}
