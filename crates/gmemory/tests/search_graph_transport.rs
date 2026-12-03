use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use axum::{Json, Router, http::StatusCode, routing::post};
use gobby_core::route_family::RouteFamily;
use gobby_memory::MemoryFamily;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};

use super::{
    HIDDEN, MEMORY, PROJECT, context_with_config, database, execute, get, pool,
    search::{SERVING_MODEL, serving_epoch},
};

const GRAPH_NAME: &str = "memory_fixture_graph";
const FIXTURE_PASSWORD: &str = "fixture-password-only";

fn resp_bulk(text: &str) -> String {
    format!("${}\r\n{text}\r\n", text.len())
}

fn compact_row(columns: &[&str], values: &[(u8, &str)]) -> String {
    let mut response = format!("*3\r\n*{}\r\n", columns.len());
    for column in columns {
        response.push_str("*2\r\n:1\r\n");
        response.push_str(&resp_bulk(column));
    }
    response.push_str(&format!("*1\r\n*{}\r\n", values.len()));
    for (marker, value) in values {
        response.push_str(&format!("*2\r\n:{marker}\r\n{}", resp_bulk(value)));
    }
    response.push_str("*0\r\n");
    response
}

pub(super) async fn read_redis_command(stream: &mut BufReader<TcpStream>) -> Option<Vec<String>> {
    let mut line = String::new();
    if stream.read_line(&mut line).await.unwrap() == 0 {
        return None;
    }
    let count: usize = line.trim_end().strip_prefix('*').unwrap().parse().unwrap();
    let mut args = Vec::with_capacity(count);
    for _ in 0..count {
        line.clear();
        stream.read_line(&mut line).await.unwrap();
        let bytes: usize = line.trim_end().strip_prefix('$').unwrap().parse().unwrap();
        let mut arg = vec![0; bytes + 2];
        stream.read_exact(&mut arg).await.unwrap();
        arg.truncate(bytes);
        args.push(String::from_utf8(arg).unwrap());
    }
    Some(args)
}

async fn serve_graph_connection(
    stream: TcpStream,
    vector_queries: Arc<AtomicUsize>,
    traversal_timeouts: Arc<Mutex<Vec<String>>>,
) {
    let mut stream = BufReader::new(stream);
    while let Some(args) = read_redis_command(&mut stream).await {
        let response = if args[0] == "GRAPH.QUERY" {
            assert_eq!(args[1], GRAPH_NAME);
            let cypher = &args[2];
            if cypher.contains("vec.cosineDistance") {
                assert!(cypher.contains(PROJECT));
                assert!(cypher.contains("0.7"));
                assert!(cypher.contains("embedding_dim"));
                assert!(cypher.contains("is_global"));
                if vector_queries.fetch_add(1, Ordering::Relaxed) == 0 {
                    compact_row(
                        &["entity_key", "name", "project_id", "score"],
                        &[(2, "seed"), (2, "Seed"), (2, PROJECT), (5, "0.9")],
                    )
                } else {
                    "-ERR Query timed out\r\n".to_owned()
                }
            } else if cypher.contains("$memory_link_limit") {
                compact_row(&["entity_key", "memory_id"], &[(2, "seed"), (2, HIDDEN)])
            } else if cypher.contains("AS related_entity_key") {
                assert_eq!(args[4], "timeout");
                traversal_timeouts.lock().unwrap().push(args[5].clone());
                compact_row(
                    &["source_key", "related_entity_key"],
                    &[(2, "seed"), (2, "neighbor")],
                )
            } else if cypher.contains("RETURN DISTINCT m.memory_id") {
                assert_eq!(args[4], "timeout");
                traversal_timeouts.lock().unwrap().push(args[5].clone());
                compact_row(&["memory_id"], &[(2, HIDDEN)])
            } else {
                "*3\r\n*0\r\n*0\r\n*0\r\n".to_owned()
            }
        } else {
            match args[0].as_str() {
                "CLIENT" => "+OK\r\n".to_owned(),
                "PING" => "+PONG\r\n".to_owned(),
                "AUTH" if args.last().is_some_and(|arg| arg == FIXTURE_PASSWORD) => {
                    "+OK\r\n".to_owned()
                }
                other => panic!("unexpected Redis command {other}"),
            }
        };
        stream.write_all(response.as_bytes()).await.unwrap();
    }
}

#[tokio::test]
async fn graph_hybrid_search_keeps_keyword_leg_when_falkor_times_out() {
    let db = database(true).await;
    execute(
        &db,
        format!(
            "INSERT INTO memories (id, project_id, content, source_type)
         VALUES ('{HIDDEN}', '{PROJECT}', 'Graph entity link only', 'agent')"
        ),
    )
    .await;

    let graph = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let graph_address = graph.local_addr().unwrap();
    let vector_queries = Arc::new(AtomicUsize::new(0));
    let traversal_timeouts = Arc::new(Mutex::new(Vec::new()));
    let graph_server = tokio::spawn({
        let vector_queries = Arc::clone(&vector_queries);
        let traversal_timeouts = Arc::clone(&traversal_timeouts);
        async move {
            while let Ok((stream, _)) = graph.accept().await {
                tokio::spawn(serve_graph_connection(
                    stream,
                    Arc::clone(&vector_queries),
                    Arc::clone(&traversal_timeouts),
                ));
            }
        }
    });
    let http = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = http.local_addr().unwrap();
    let app = Router::new()
        .route(
            "/v1/embeddings",
            post(|Json(request): Json<Value>| async move {
                assert_eq!(request["model"], SERVING_MODEL);
                Json(json!({"data": [{"index": 0, "embedding": [1.0, 0.0, 0.0]}]}))
            }),
        )
        .route(
            "/collections/{collection}/points/search",
            post(|| async { Json(json!({"result": [], "status": "ok"})) }),
        )
        .route(
            "/collections/{collection}/points",
            post(|| async { Json(json!({"result": [], "status": "ok"})) }),
        );
    let server = tokio::spawn(async move { axum::serve(http, app).await.unwrap() });
    let config = serving_epoch(
        &db,
        &format!("http://{address}/v1"),
        json!({
            "databases.qdrant.url": format!("http://{address}"),
            "databases.falkordb.host": "127.0.0.1",
            "databases.falkordb.port": graph_address.port(),
            "databases.falkordb.password": FIXTURE_PASSWORD,
            "databases.falkordb.graph_name": GRAPH_NAME,
            "databases.falkordb.graph_search": true,
            "databases.falkordb.graph_min_score": 0.7,
            "memory.graph_related_expansion_timeout_seconds": 0.5,
        }),
    )
    .await;
    let memory = MemoryFamily::record_fixture();
    let family: &dyn RouteFamily<()> = &memory;
    family
        .start(&context_with_config(pool(db.url()), config))
        .await
        .unwrap();

    let path = format!("/api/memories/search?q=Corpus&limit=2&project_id={PROJECT}");
    let (status, healthy) = get(family, &path).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(healthy["count"], 2);
    let first = &healthy["results"][0];
    assert_eq!(first["id"], HIDDEN);
    assert_eq!(first["search_via"], "graph");
    assert_eq!(first["ranking_mode"], "graph_synthetic");
    assert!(first.get("graph_confidence").is_none());
    assert!((first["undecayed_similarity"].as_f64().unwrap() - 0.81).abs() < 1e-9);
    assert!(first["raw_semantic_score"].is_null());
    assert_eq!(healthy["results"][1]["id"], MEMORY);

    let (status, degraded) = get(family, &path).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(degraded["count"], 1);
    assert_eq!(degraded["results"][0]["id"], MEMORY);
    assert_eq!(degraded["results"][0]["search_via"], "keyword");
    assert!(degraded["results"][0]["undecayed_similarity"].is_null());
    assert_eq!(vector_queries.load(Ordering::Relaxed), 2);
    assert_eq!(
        *traversal_timeouts.lock().unwrap(),
        ["14000", "14000"],
        "the prompt neighbor reply reached the related-link query under the sub-second budget"
    );
    graph_server.abort();
    server.abort();
}
