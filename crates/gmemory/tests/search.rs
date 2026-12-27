use std::{
    future::pending,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use axum::{Json, Router, extract::Path, http::StatusCode, routing::post};
use gobby_core::{
    bootstrap::RouteBackend,
    config::QdrantConfig,
    family::{
        ConfigEpoch,
        lifecycle::{ActivationEntry, activate_families},
    },
    route_family::RouteFamily,
};
use gobby_memory::{
    MemoryFamily,
    search::{CandidateVectorError, retrieve_candidate_vectors},
};
use serde_json::{Value, json};
use tokio::net::TcpListener;

use super::{HIDDEN, MEMORY, PROJECT, context, context_with_config, database, execute, get, pool};

const SEARCH_FIXTURE: &str = include_str!("../../../tests/contracts/v3/memory_search_ok.json");
const OTHER_PROJECT: &str = "00000000-0000-4000-8000-0000000000aa";
const SEARCH: &str = "/api/memories/search";
pub(super) const SERVING_MODEL: &str = "synthetic-serving-model";
pub(super) const SERVING_COLLECTION: &str = "memories@3-a1b2c3d4";
const DUPLICATE: &str = "01c532a9-91d3-55d0-8bd2-534f4e767e42";
const SEMANTIC: &str = "02c532a9-91d3-55d0-8bd2-534f4e767e42";
const MISSING: &str = "03c532a9-91d3-55d0-8bd2-534f4e767e42";

fn epoch(values: Value) -> ConfigEpoch {
    ConfigEpoch {
        revision: 0,
        active_values: Arc::new(values.as_object().unwrap().clone()),
    }
}

pub(super) async fn serving_epoch(
    db: &gobby_test_support::database::RunDatabase,
    embedding_base: &str,
    values: Value,
) -> ConfigEpoch {
    serving_epoch_with_dim(db, embedding_base, values, 3).await
}

async fn serving_epoch_with_dim(
    db: &gobby_test_support::database::RunDatabase,
    embedding_base: &str,
    mut values: Value,
    dim: usize,
) -> ConfigEpoch {
    let revision = 12;
    let completed = json!({
        "run_id": "3-a1b2c3d4",
        "committed_revision": 9,
        "physical_names": {"memories": SERVING_COLLECTION},
        "old_physical_names": {},
        "caught_up_watermark": 42,
        "catalog_key": "synthetic",
        "target_dim": dim,
        "target_model": SERVING_MODEL,
        "target_query_prefix": "query: ",
        "target_api_base": embedding_base,
    });
    let mut sql = format!("UPDATE config_state SET revision = {revision} WHERE id IS TRUE;");
    for (key, value) in [
        ("ai.embeddings.model", json!(SERVING_MODEL)),
        ("ai.embeddings.dim", json!(dim)),
        ("ai.embeddings.catalog_key", json!("synthetic")),
        ("ai.embeddings.query_prefix", json!("query: ")),
        ("ai.embeddings.api_base", json!(embedding_base)),
        ("ai.embeddings.completed_switch", completed),
    ] {
        values[key] = value.clone();
        sql.push_str(&format!(
            "INSERT INTO config_store (key, value, revision) VALUES ('{key}', '{}', 9) \
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, revision = EXCLUDED.revision;",
            value.to_string().replace('\'', "''"),
        ));
    }
    sql.push_str(
        "UPDATE config_store SET is_secret = TRUE WHERE key = 'ai.embeddings.completed_switch';",
    );
    execute(db, sql).await;
    ConfigEpoch {
        revision,
        ..epoch(values)
    }
}

#[tokio::test]
async fn native_memory_search_uses_registered_embedding_dimension_when_omitted() {
    let (status, body, requests) = search_with_embedding_dimension(None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(requests, ["embedding", "query", "candidates"]);
    assert_eq!(body["results"][0]["id"], MEMORY);
    assert_eq!(body["results"][0]["search_via"], "semantic|keyword");
}

#[tokio::test]
async fn native_memory_search_refuses_a_malformed_embedding_dimension() {
    let (status, body, requests) = search_with_embedding_dimension(Some(json!("malformed"))).await;
    assert!(requests.is_empty());
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["code"], "memory_unavailable");
}

async fn search_with_embedding_dimension(
    value: Option<Value>,
) -> (StatusCode, Value, Vec<&'static str>) {
    const REGISTERED_DIM: usize = 1024;
    const DIM_KEY: &str = "ai.embeddings.dim";
    let db = database(true).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let embeddings = Arc::clone(&requests);
    let vectors = Arc::clone(&requests);
    let points = Arc::clone(&requests);
    let app = Router::new()
        .route(
            "/v1/embeddings",
            post(move |Json(body): Json<Value>| {
                let embeddings = Arc::clone(&embeddings);
                async move {
                    assert_eq!(body["model"], SERVING_MODEL);
                    embeddings.lock().unwrap().push("embedding");
                    Json(json!({"data": [{"index": 0, "embedding": vec![1.0; REGISTERED_DIM]}]}))
                }
            }),
        )
        .route(
            "/collections/{collection}/points/search",
            post(move |Path(collection): Path<String>, Json(body): Json<Value>| {
                let vectors = Arc::clone(&vectors);
                async move {
                    assert_eq!(collection, SERVING_COLLECTION);
                    assert_eq!(body["vector"].as_array().unwrap().len(), REGISTERED_DIM);
                    vectors.lock().unwrap().push("query");
                    Json(json!({"result": [{"id": MEMORY, "score": 1.0}], "status": "ok"}))
                }
            }),
        )
        .route(
            "/collections/{collection}/points",
            post(move |Path(collection): Path<String>, Json(body): Json<Value>| {
                let points = Arc::clone(&points);
                async move {
                    assert_eq!(collection, SERVING_COLLECTION);
                    assert_eq!(body["ids"], json!([MEMORY]));
                    points.lock().unwrap().push("candidates");
                    Json(json!({"result": [{"id": MEMORY, "vector": vec![1.0; REGISTERED_DIM]}], "status": "ok"}))
                }
            }),
        );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut epoch = serving_epoch_with_dim(
        &db,
        &format!("http://{address}/v1"),
        json!({"databases.qdrant.url": format!("http://{address}")}),
        REGISTERED_DIM,
    )
    .await;
    let active = Arc::make_mut(&mut epoch.active_values);
    if let Some(value) = value {
        active.insert(DIM_KEY.into(), value);
    } else {
        active.remove(DIM_KEY);
    }
    let family = MemoryFamily::serve_records(true);
    let family: &dyn RouteFamily<()> = &family;
    family
        .start(&context_with_config(pool(db.url()), epoch))
        .await
        .unwrap();
    let (status, body) = get(family, &format!("{SEARCH}?q=Corpus&project_id={PROJECT}")).await;
    server.abort();
    let requests = requests.lock().unwrap().clone();
    (status, body, requests)
}

#[tokio::test]
async fn search_matches_python() {
    let db = database(true).await;
    let family = MemoryFamily::record_fixture();
    let family: &dyn RouteFamily<()> = &family;
    family.start(&context(pool(db.url()))).await.unwrap();

    let fixture: Value = serde_json::from_str(SEARCH_FIXTURE).unwrap();
    let path = format!("{SEARCH}?q=corpus+search+probe&project_id={OTHER_PROJECT}");
    assert_eq!(
        get(family, &path).await,
        (StatusCode::OK, fixture["response"]["body"].clone())
    );
    let (status, body) = get(family, &format!("{SEARCH}?q=Corpus&project_id={PROJECT}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["count"], 1);
    assert_eq!(body["results"][0]["id"], MEMORY);
    assert_eq!(body["results"][0]["ranking_score"], 1.0);
    assert_eq!(body["results"][0]["search_via"], "keyword");
    assert!(body["results"][0].get("similarity").is_none());
}

#[tokio::test]
async fn degraded_search_matches_python() {
    let db = database(true).await;
    execute(
        &db,
        format!(
            "INSERT INTO memories (id, project_id, content, deleted_at)
             VALUES ('{HIDDEN}', '{PROJECT}', 'Corpus hidden', now())"
        ),
    )
    .await;
    let family = MemoryFamily::record_fixture();
    let family: &dyn RouteFamily<()> = &family;
    family.start(&context(pool(db.url()))).await.unwrap();

    let (status, body) = get(
        family,
        &format!("{SEARCH}?q=Corpus%20AND%20%28&project_id={PROJECT}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["count"], 1);
    assert_eq!(body["results"][0]["id"], MEMORY);
    assert_eq!(body["results"][0]["search_via"], "keyword");
}

#[tokio::test]
async fn hybrid_search_keeps_scores_and_backfills_active_distinct_rows() {
    let db = database(true).await;
    execute(
        &db,
        format!(
            "UPDATE memories SET updated_at = now() - interval '30 days' WHERE id = '{MEMORY}';
             INSERT INTO memories (id, project_id, content, source_type, deleted_at) VALUES
               ('{DUPLICATE}', '{PROJECT}', 'Equivalent stored wording', 'agent', NULL),
               ('{SEMANTIC}', '{PROJECT}', 'Only the vector leg finds this', 'agent', NULL),
               ('{HIDDEN}', '{PROJECT}', 'Corpus deleted', 'agent', now())"
        ),
    )
    .await;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let widths = Arc::new(Mutex::new(Vec::new()));
    let stalled = Arc::new(AtomicBool::new(false));
    let app = Router::new()
        .route(
            "/v1/embeddings",
            post(|Json(request): Json<Value>| async move {
                assert_eq!(request["model"], SERVING_MODEL);
                assert_eq!(request["input"], "query: Corpus");
                Json(json!({"data": [{"index": 0, "embedding": [1.0, 0.0, 0.0]}]}))
            }),
        )
        .route(
            "/collections/{collection}/points/search",
            post({
                let widths = Arc::clone(&widths);
                let stalled = Arc::clone(&stalled);
                move |Path(collection): Path<String>, Json(request): Json<Value>| async move {
                    assert_eq!(collection, SERVING_COLLECTION);
                    assert_eq!(request["vector"], json!([1.0, 0.0, 0.0]));
                    let limit = request["limit"].as_u64().unwrap();
                    widths.lock().unwrap().push(limit);
                    if stalled.load(Ordering::Relaxed) {
                        return pending::<Json<Value>>().await;
                    }
                    let mut hits = vec![
                        json!({"id": MEMORY, "score": 1.0}),
                        json!({"id": DUPLICATE, "score": 0.925}),
                        json!({"id": HIDDEN, "score": 0.97}),
                        json!({"id": MISSING, "score": 0.95}),
                    ];
                    if limit > 4 {
                        hits.push(json!({"id": SEMANTIC, "score": 0.73}));
                    }
                    Json(json!({"result": hits, "status": "ok"}))
                }
            }),
        )
        .route(
            "/collections/{collection}/points",
            post(
                |Path(collection): Path<String>, Json(request): Json<Value>| async move {
                    assert_eq!(collection, SERVING_COLLECTION);
                    assert_eq!(request["with_vector"], true);
                    let ids = request["ids"].as_array().unwrap();
                    let points: Vec<Value> = ids
                        .iter()
                        .filter_map(|id| match id.as_str()? {
                            MEMORY => Some(json!({"id": id, "vector": [1.0, 0.0, 0.0]})),
                            DUPLICATE => Some(json!({"id": id, "vector": [0.925, 0.38, 0.0]})),
                            _ => None,
                        })
                        .collect();
                    Json(json!({"result": points, "status": "ok"}))
                },
            ),
        );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let family = MemoryFamily::record_fixture();
    let family: &dyn RouteFamily<()> = &family;
    let epoch = serving_epoch(
        &db,
        &format!("http://{address}/v1"),
        json!({
            "databases.qdrant.url": format!("http://{address}"),
            "databases.falkordb.graph_search": false,
            "databases.falkordb.rrf_k": 10
        }),
    )
    .await;
    family
        .start(&context_with_config(pool(db.url()), epoch))
        .await
        .unwrap();

    let path = format!("{SEARCH}?q=Corpus&project_id={PROJECT}&limit=2");
    let (status, body) = get(family, &path).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["count"], 2);
    let first = &body["results"][0];
    assert_eq!(first["id"], MEMORY);
    assert_eq!(first["search_via"], "semantic|keyword");
    assert_eq!(first["ranking_mode"], "rrf");
    assert_eq!(first["raw_semantic_score"], 1.0);
    assert_eq!(first["undecayed_similarity"], 1.2);
    assert_eq!(
        (
            first["ranking_score"].as_f64().unwrap(),
            &body["results"][1]["raw_semantic_score"],
        ),
        (2.0 / 61.0, &json!(0.73)),
        "vector-plus-keyword RRF uses k=60 and keeps Qdrant's raw score precision"
    );
    assert!((first["ranking_score"].as_f64().unwrap() - 2.0 / 61.0).abs() < 1e-9);
    assert!((first["temporal_decay_factor"].as_f64().unwrap() - 0.5).abs() < 0.001);
    assert_eq!(body["results"][1]["id"], SEMANTIC);
    assert_eq!(body["results"][1]["search_via"], "semantic");
    assert_eq!(*widths.lock().unwrap(), [4, 8]);

    stalled.store(true, Ordering::Relaxed);
    let (status, degraded) = get(family, &path).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(degraded["count"], 1);
    let fallback = &degraded["results"][0];
    assert_eq!(fallback["id"], MEMORY);
    assert_eq!(fallback["search_via"], "keyword");
    assert_eq!(fallback["ranking_mode"], "nonsemantic_fallback");
    assert!(fallback["raw_semantic_score"].is_null());
    assert_eq!(*widths.lock().unwrap(), [4, 8, 4]);
    server.abort();
}

#[tokio::test]
async fn surfaced_stats_match_python() {
    let db = database(true).await;
    let family = MemoryFamily::record_fixture();
    let family: &dyn RouteFamily<()> = &family;
    family.start(&context(pool(db.url()))).await.unwrap();
    let mut responses = Vec::new();
    for _ in 0..2 {
        responses.push(get(family, &format!("{SEARCH}?q=Corpus")).await.0);
    }
    let (_, record) = get(family, &format!("/api/memories/{MEMORY}")).await;
    assert_eq!(responses, [StatusCode::OK, StatusCode::OK]);
    assert_eq!(record["surfaced_count"], 1);
    assert_eq!(record["access_count"], 0);
    assert!(record["last_surfaced_at"].is_string());
}

#[tokio::test]
async fn compare_backend_rolls_back_surfaced_stats() {
    static FAMILY: LazyLock<MemoryFamily> = LazyLock::new(MemoryFamily::record_fixture);
    let db = database(true).await;
    let family: &'static dyn RouteFamily<()> = &*FAMILY;
    let ctx = context(pool(db.url()));
    family.start(&ctx).await.unwrap();
    activate_families(
        &[ActivationEntry {
            family,
            backend: RouteBackend::Compare,
        }],
        &ctx,
        Duration::ZERO,
    )
    .await
    .unwrap();

    let (status, body) = get(family, &format!("{SEARCH}?q=Corpus")).await;
    let (_, record) = get(family, &format!("/api/memories/{MEMORY}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["count"], 1);
    assert_eq!(record["surfaced_count"], 0);
    assert!(record["last_surfaced_at"].is_null());

    execute(
        &db,
        format!(
            "INSERT INTO memories (id, project_id, content)
             VALUES ('{HIDDEN}', '{PROJECT}', 'Another Corpus record');
             CREATE FUNCTION refuse_fixture_surfaced_write() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 IF NEW.id = '{HIDDEN}' THEN RAISE EXCEPTION 'fixture surfaced write failed'; END IF;
                 RETURN NEW;
             END;
             $$;
             CREATE TRIGGER fixture_surfaced_write_failure BEFORE UPDATE OF surfaced_count ON memories
             FOR EACH ROW EXECUTE FUNCTION refuse_fixture_surfaced_write();"
        ),
    )
    .await;
    let (status, body) = get(family, &format!("{SEARCH}?q=Corpus")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["count"], 2);
    for id in [MEMORY, HIDDEN] {
        let (_, record) = get(family, &format!("/api/memories/{id}")).await;
        assert_eq!(record["surfaced_count"], 0);
        assert!(record["last_surfaced_at"].is_null());
    }
}

#[tokio::test]
async fn stats_vector_count_matches_python() {
    let db = database(true).await;
    let family = MemoryFamily::record_fixture();
    let family: &dyn RouteFamily<()> = &family;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let stub = Router::new().route(
        "/collections/{collection}/points/count",
        post(
            |Path(collection): Path<String>, Json(request): Json<Value>| async move {
                assert_eq!(collection, SERVING_COLLECTION);
                assert_eq!(request["exact"], true);
                Json(json!({"result": {"count": 7}, "status": "ok", "time": 0.0}))
            },
        ),
    );
    let server = tokio::spawn(async move { axum::serve(listener, stub).await.unwrap() });
    let epoch = serving_epoch(
        &db,
        &format!("http://{address}/v1"),
        json!({"databases.qdrant.url": format!("http://{address}")}),
    )
    .await;
    family
        .start(&context_with_config(pool(db.url()), epoch))
        .await
        .unwrap();

    let initial = get(family, "/api/memories/stats").await;
    let empty = get(
        family,
        &format!("/api/memories/stats?project_id={OTHER_PROJECT}"),
    )
    .await;
    server.abort();
    let _ = server.await;
    let unavailable = get(family, "/api/memories/stats").await;

    assert_eq!(initial.0, StatusCode::OK);
    assert_eq!(initial.1["vector_count"], 7);
    assert_eq!(empty.0, StatusCode::OK);
    assert!(empty.1.get("vector_count").is_none());
    assert_eq!(unavailable.0, StatusCode::OK);
    assert_eq!(unavailable.1["vector_count"], -1);
}

#[tokio::test]
async fn qdrant_retrieval_returns_vectors() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let stub = Router::new()
        .route(
            "/collections/memories/points",
            post(|Json(request): Json<Value>| async move {
                assert_eq!(request["ids"], json!([MEMORY, HIDDEN]));
                assert_eq!(request["with_vector"], true);
                assert_eq!(request["with_payload"], false);
                Json(json!({"result": [{"id": MEMORY, "vector": [1.0, 0.0]}], "status": "ok"}))
            }),
        )
        .route(
            "/collections/missing/points",
            post(|| async { StatusCode::NOT_FOUND }),
        );
    let server = tokio::spawn(async move { axum::serve(listener, stub).await.unwrap() });
    let (records, missing) = tokio::task::spawn_blocking(move || {
        let config = QdrantConfig {
            url: Some(format!("http://{address}")),
            api_key: None,
        };
        let ids = [MEMORY.to_owned(), HIDDEN.to_owned()];
        (
            retrieve_candidate_vectors(&config, "memories", &ids),
            retrieve_candidate_vectors(&config, "missing", &ids),
        )
    })
    .await
    .unwrap();
    server.abort();
    let _ = server.await;
    assert_eq!(records, Ok([(MEMORY.to_owned(), vec![1.0, 0.0])].into()));
    assert_eq!(missing, Err(CandidateVectorError::MissingCollection));
}
