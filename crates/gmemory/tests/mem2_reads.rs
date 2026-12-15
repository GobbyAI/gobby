//! MEM-2 graph-read parity against frozen Python records and isolated stores.

use std::{path::PathBuf, sync::Arc, time::Duration};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use gobby_core::{
    admission::{Admission, Caller},
    config::FalkorConfig,
    falkor::GraphClient,
    family::{
        ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, FramePublisher,
        PublishRefused, config_channel,
    },
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    route_family::RouteFamily,
    schema::{SchemaRunner, schema_identity},
};
use gobby_memory::MemoryFamily;
use gobby_test_support::{
    database::{RunDatabase, start_migrated_run_database},
    hub_guard::{check_test_hub, database_url_for_tests},
};
use serde_json::{Value, json};
use tower::ServiceExt;

const MEMORY_GRAPH: &str = include_str!("../../../tests/contracts/v3/memory_graph_ok.json");
const GRAPH_LIMIT: &str =
    include_str!("../../../tests/contracts/v3/memory_graph_memory_limit_zero.json");
const COUNTS: &str = include_str!("../../../tests/contracts/v3/memory_graph_counts_ok.json");
const NO_COUNTS: &str =
    include_str!("../../../tests/contracts/v3/memory_graph_counts_no_graph.json");
const ENTITIES: &str = include_str!("../../../tests/contracts/v3/memory_graph_entities_ok.json");
const ENTITY_LIMIT: &str =
    include_str!("../../../tests/contracts/v3/memory_graph_entities_limit_negative.json");
const NEIGHBORS: &str = include_str!("../../../tests/contracts/v3/memory_graph_neighbors_ok.json");
const NO_NEIGHBORS: &str =
    include_str!("../../../tests/contracts/v3/memory_graph_neighbors_no_graph.json");
const SUPPLEMENTAL: &str = include_str!("fixtures/mem2/reads.json");

struct NoPublisher;

impl FramePublisher for NoPublisher {
    fn publish_frames(&self, _: &Value, _: Vec<String>) -> Result<(), PublishRefused> {
        Err(PublishRefused)
    }
}

async fn database() -> RunDatabase {
    tokio::task::spawn_blocking(|| {
        let url = database_url_for_tests().expect("set isolated test hub URL");
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
            .expect("use isolated test hub");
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
        .expect("clone migrated test database")
    })
    .await
    .expect("database fixture task")
}

async fn seed_supplemental(db: &RunDatabase) {
    let url = db.url().to_owned();
    tokio::task::spawn_blocking(move || {
        let mut connection =
            connect_readwrite_without_grant(&url).expect("private seed connection");
        connection
            .batch_execute(SUPPLEMENTAL_SEED)
            .expect("seed captured graph cases");
    })
    .await
    .expect("seed fixture task");
}

fn context(db: &RunDatabase, values: Value) -> FamilyContext {
    let pool = Arc::new(
        Pool::build(
            db.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-memory-graph-read-test".into(),
                acquire_timeout: Duration::from_secs(1),
            },
        )
        .expect("build isolated pool"),
    );
    let (config_publisher, config) = config_channel(ConfigEpoch {
        revision: 0,
        active_values: Arc::new(values.as_object().unwrap().clone()),
    });
    FamilyContext::new(ContextParts {
        publisher: Arc::new(NoPublisher),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(pool),
        config,
        home: PathBuf::new(),
        degraded: DegradedServices::default(),
        config_publisher,
        startup: None,
        extensions: Extensions::new(),
    })
}

async fn router(context: &FamilyContext) -> Router {
    let family = MemoryFamily::record_fixture();
    let family: &dyn RouteFamily<()> = &family;
    family
        .start(context)
        .await
        .expect("start in-process memory fixture");
    family.router()
}

async fn get(router: &Router, path: &str) -> (StatusCode, Option<Value>) {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(path)
                .extension(Admission::Admitted(Caller::BreakGlass))
                .body(Body::empty())
                .expect("valid fixture request"),
        )
        .await
        .expect("route request");
    let (parts, body) = response.into_parts();
    let data = to_bytes(body, usize::MAX).await.expect("response body");
    (parts.status, serde_json::from_slice(&data).ok())
}

async fn compare_http(router: &Router, fixture: &Value, differences: &mut Vec<String>) {
    let path = fixture["request"]["path"].as_str().expect("case path");
    let query = fixture["request"]["query"]
        .as_object()
        .expect("case query")
        .iter()
        .map(|(key, value)| format!("{key}={}", value.as_str().unwrap()))
        .collect::<Vec<_>>()
        .join("&");
    let path = if query.is_empty() {
        path.to_owned()
    } else {
        format!("{path}?{query}")
    };
    let (actual_status, mut actual_body) = get(router, &path).await;
    let expected_status = fixture["response"]["status"].as_u64().unwrap();
    let expected_body = &fixture["response"]["body"];
    if expected_body["graph"] == "@mask@"
        && let Some(body) = &mut actual_body
        && body["graph"].as_str().is_some_and(|name| !name.is_empty())
    {
        body["graph"] = Value::String("@mask@".into());
    }
    if u64::from(actual_status.as_u16()) != expected_status
        || actual_body.as_ref() != Some(expected_body)
    {
        differences.push(format!(
            "{}: expected {expected_status} {expected_body}, got {actual_status} {actual_body:?}",
            fixture["name"]
        ));
    }
}

struct IsolatedGraph {
    client: Option<GraphClient>,
    values: Value,
}

impl IsolatedGraph {
    fn empty(db: &RunDatabase) -> Self {
        let host = std::env::var("GOBBY_TEST_FALKOR_HOST").expect("set isolated graph host");
        let port = std::env::var("GOBBY_TEST_FALKOR_PORT")
            .expect("set isolated graph port")
            .parse::<u16>()
            .expect("valid isolated graph port");
        assert_eq!((host.as_str(), port), ("127.0.0.1", 26379));
        let password =
            std::env::var("GOBBY_TEST_FALKOR_PASSWORD").expect("set isolated graph credential");
        let name = format!("mem2_read_{}", db.name().expect("private database name"));
        let config = FalkorConfig {
            host: host.clone(),
            port,
            password: Some(password.clone()),
        };
        let mut client = GraphClient::from_config(&config, &name).expect("connect isolated graph");
        client
            .query("RETURN 1 AS value", None)
            .expect("initialize private graph");
        Self {
            client: Some(client),
            values: json!({
                "databases.falkordb.host": host,
                "databases.falkordb.port": port,
                "databases.falkordb.password": password,
                "databases.falkordb.graph_name": name,
                "databases.falkordb.graph_search": true,
            }),
        }
    }

    fn close(mut self) {
        if let Some(mut client) = self.client.take() {
            client
                .delete_graph()
                .expect("delete only this fixture graph");
        }
    }
}

impl Drop for IsolatedGraph {
    fn drop(&mut self) {
        if let Some(mut client) = self.client.take()
            && client.delete_graph().is_err()
        {
            eprintln!("could not delete the private graph fixture during cleanup");
        }
    }
}

#[tokio::test]
async fn graph_reads_match_python() {
    let db = database().await;
    let without_graph = router(&context(&db, json!({}))).await;
    let mut differences = Vec::new();
    for case in [
        MEMORY_GRAPH,
        GRAPH_LIMIT,
        NO_COUNTS,
        NO_NEIGHBORS,
        ENTITY_LIMIT,
    ] {
        let fixture = serde_json::from_str(case).expect("recorded Python HTTP case");
        compare_http(&without_graph, &fixture, &mut differences).await;
    }

    let graph = IsolatedGraph::empty(&db);
    let configured = router(&context(&db, graph.values.clone())).await;
    for case in [COUNTS, ENTITIES, NEIGHBORS] {
        let fixture = serde_json::from_str(case).expect("recorded Python HTTP case");
        compare_http(&configured, &fixture, &mut differences).await;
    }

    seed_supplemental(&db).await;
    let capture: Value = serde_json::from_str(SUPPLEMENTAL).expect("supplemental Python capture");
    let cases = capture["http"].as_array().expect("captured HTTP cases");
    assert_eq!(cases.len(), 4);
    // Own the port for the duration of the test and close each accepted stream.
    // The graph client sees a transport error without reaching a shared service.
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind private graph fault fixture");
    let port = listener.local_addr().expect("private graph address").port();
    let connection_closer = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            drop(stream);
        }
    });
    let unavailable = router(&context(
        &db,
        json!({
            "databases.falkordb.host": "127.0.0.1",
            "databases.falkordb.port": port,
            "databases.falkordb.password": "fixture",
            "databases.falkordb.graph_name": "mem2_unavailable",
        }),
    ))
    .await;
    for case in cases {
        let router = if case["response"]["status"] == 502 {
            &unavailable
        } else {
            &without_graph
        };
        compare_http(router, case, &mut differences).await;
    }
    connection_closer.abort();
    graph.close();
    assert!(
        differences.is_empty(),
        "Python graph-read parity:\n{}",
        differences.join("\n")
    );
}

const RELATED: &str =
    include_str!("../../../tests/contracts/v3/memory_mcp_get_related_memories_ok.json");
const RELATED_MISSING: &str =
    include_str!("../../../tests/contracts/v3/memory_mcp_get_related_memories_absent.json");
const RELATED_ERROR: &str =
    include_str!("../../../tests/contracts/v3/memory_mcp_get_related_memories_internal_error.json");
const GRAPH_SEARCH: &str =
    include_str!("../../../tests/contracts/v3/memory_mcp_search_knowledge_graph_ok.json");
const RELATED_SEED: &str =
    include_str!("../../../tests/contracts/v3/seeds/memory_mcp_get_related_memories_ok.sql");
const RELATED_ERROR_SEED: &str = include_str!(
    "../../../tests/contracts/v3/seeds/memory_mcp_get_related_memories_internal_error.sql"
);
const PROJECT: &str = "c4e3a0fe-679e-5d3c-86e9-647ac37390a6";
const ERROR_PROJECT: &str = "76e1eb76-8df6-561f-a949-ca93f3a407fd";

async fn compare_mcp(
    context: &FamilyContext,
    project: &str,
    fixture: &Value,
    differences: &mut Vec<String>,
) {
    let invocation = &fixture["invocation"];
    // The v3 REST corpus records proxy replies. The supplemental capture and
    // native fixture both observe the direct tool payload.
    let actual = gobby_memory::graph::read_tool_fixture(
        context,
        project,
        invocation["tool"].as_str().expect("recorded tool name"),
        &invocation["arguments"],
    )
    .await
    .map(|mut response| {
        if invocation["transport"] == "rest"
            && response["success"] == true
            && let Some(payload) = response.as_object_mut()
        {
            payload.remove("success");
            return json!({"success": true, "result": payload});
        }
        response
    });
    let expected = &fixture["response"];
    if actual.as_ref() != Some(expected) {
        differences.push(format!(
            "{}: expected {expected}, got {actual:?}",
            fixture["name"]
        ));
    }
}

#[tokio::test]
async fn read_tools_match_python() {
    let db = database().await;
    let url = db.url().to_owned();
    tokio::task::spawn_blocking(move || {
        let mut connection =
            connect_readwrite_without_grant(&url).expect("private seed connection");
        for project in [PROJECT, ERROR_PROJECT] {
            connection
                .execute(
                    "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'graph read fixture ' || $1::text)",
                    &[&project],
                )
                .expect("seed fixture project");
        }
        connection
            .batch_execute(RELATED_SEED)
            .expect("seed related-memory case");
        connection
            .batch_execute(RELATED_ERROR_SEED)
            .expect("seed related-memory error case");
    })
    .await
    .expect("seed fixture task");

    let frozen_context = context(&db, json!({}));
    let mut differences = Vec::new();
    for (source, project) in [
        (RELATED, PROJECT),
        (RELATED_MISSING, PROJECT),
        (RELATED_ERROR, ERROR_PROJECT),
        (GRAPH_SEARCH, PROJECT),
    ] {
        let fixture: Value = serde_json::from_str(source).expect("recorded Python tool case");
        compare_mcp(&frozen_context, project, &fixture, &mut differences).await;
    }
    let supplemental_db = database().await;
    seed_supplemental(&supplemental_db).await;
    let supplemental_context = context(&supplemental_db, json!({}));
    let capture: Value = serde_json::from_str(SUPPLEMENTAL).expect("supplemental Python capture");
    let cases = capture["mcp"].as_array().expect("captured MCP cases");
    assert_eq!(cases.len(), 1);
    for fixture in cases {
        let project = fixture["project_id"].as_str().expect("recorded project ID");
        compare_mcp(&supplemental_context, project, fixture, &mut differences).await;
    }
    assert!(
        differences.is_empty(),
        "Python read-tool parity:\n{}",
        differences.join("\n")
    );
}

// Seed from the Python capture, order 2390.
const SUPPLEMENTAL_SEED: &str = r#"
-- Apply only to a migrated private fixture database. The recorder creates the current project.
-- Use the ID from the existing related-memory success case for that project.
INSERT INTO projects (id, name)
VALUES ('c4e3a0fe-679e-5d3c-86e9-647ac37390a6', 'MEM-2 capture'),
       ('17d6bf5e-6aad-4227-8a4a-cc62ff826bdf', 'MEM-2 second project')
ON CONFLICT (id) DO NOTHING;

INSERT INTO memories (id, project_id, is_global, content, source_type, created_at, updated_at)
VALUES
    ('4fd029ab-d719-5af7-b3ff-9b9f4b8d0cc4', 'c4e3a0fe-679e-5d3c-86e9-647ac37390a6', false,
     'Read graph source', 'user', '2026-01-04 00:00:00+00', '2026-01-04 00:00:00+00'),
    ('17087e63-b011-43fa-8e91-b2f210afbe41', 'c4e3a0fe-679e-5d3c-86e9-647ac37390a6', false,
     'Read graph retained target', 'user', '2026-01-03 00:00:00+00', '2026-01-03 00:00:00+00'),
    ('96a0617a-bee5-4495-a413-5a3b1a6bb773', 'c4e3a0fe-679e-5d3c-86e9-647ac37390a6', false,
     'Read graph older target', 'user', '2026-01-02 00:00:00+00', '2026-01-02 00:00:00+00'),
    ('96973d11-830e-415e-b802-f3c985f25a46', '17d6bf5e-6aad-4227-8a4a-cc62ff826bdf', false,
     'Read graph second project', 'user', '2026-01-05 00:00:00+00', '2026-01-05 00:00:00+00');

INSERT INTO memory_crossrefs (source_id, target_id, similarity, created_at)
VALUES
    ('4fd029ab-d719-5af7-b3ff-9b9f4b8d0cc4', '17087e63-b011-43fa-8e91-b2f210afbe41', 0.875,
     '2026-01-04 00:00:00+00'),
    ('4fd029ab-d719-5af7-b3ff-9b9f4b8d0cc4', '96a0617a-bee5-4495-a413-5a3b1a6bb773', 0.25,
     '2026-01-04 00:00:00+00');
"#;
