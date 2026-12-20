//! Direct plain-read oracle probes with pre-resolved synthetic project facts.

use super::{
    MEMORY, PROJECT, context, context_with_config, database, execute, get, pool,
    search::serving_epoch,
};
use axum::{Json, Router, routing::post};
use gobby_core::route_family::RouteFamily;
use gobby_memory::MemoryFamily;
use serde_json::{Value, json};
use tokio::net::TcpListener;

#[tokio::test]
async fn memory_id_resolution_matches_python() {
    let db = database(true).await;
    const FIRST: &str = "1234abcd-0000-4000-8000-000000000001";
    const SECOND: &str = "1234abcd-0000-4000-8000-000000000002";
    const DELETED: &str = "abcd1234-0000-4000-8000-000000000003";
    execute(
        &db,
        format!(
            "INSERT INTO memories (id,project_id,memory_type,content,deleted_at) VALUES
        ('{FIRST}','{PROJECT}','fact','first ordinary candidate',NULL),
        ('{SECOND}','{PROJECT}','fact','second ordinary candidate',NULL),
        ('{DELETED}','{PROJECT}','fact','archived ordinary candidate',now());"
        ),
    )
    .await;
    let family = MemoryFamily::record_fixture();
    RouteFamily::<()>::start(&family, &context(pool(db.url())))
        .await
        .unwrap();
    for (reference, id) in [
        ("a1c532a9", MEMORY),
        (MEMORY, MEMORY),
        ("A1C532A9-91D3-55D0-8BD2-534F4E767E42", MEMORY),
        ("abcd1234", DELETED),
        (DELETED, DELETED),
    ] {
        let actual = family
            .resolve_memory_fixture(reference, Some(PROJECT))
            .await
            .unwrap();
        assert_eq!(actual, json!({"success":true,"id":id}), "{reference}");
    }
    for reference in ["99999999", "ordinary-unknown-reference"] {
        let actual = family
            .resolve_memory_fixture(reference, Some(PROJECT))
            .await
            .unwrap();
        assert_eq!(
            actual,
            json!({"success":false,"error":format!("Memory {reference} not found")})
        );
    }
    let ambiguous = family
        .resolve_memory_fixture("1234abcd", Some(PROJECT))
        .await
        .unwrap();
    assert_eq!(ambiguous["success"], false);
    let actual = ambiguous["error"].as_str().unwrap();
    assert!(
        actual
            == format!("Memory reference '1234abcd' is ambiguous; candidates: {FIRST}, {SECOND}")
            || actual
                == format!(
                    "Memory reference '1234abcd' is ambiguous; candidates: {SECOND}, {FIRST}"
                ),
        "{actual}",
    );
}

#[tokio::test]
async fn similarity_probe_does_not_surface() {
    let db = database(true).await;
    let family = MemoryFamily::record_fixture();
    RouteFamily::<()>::start(&family, &context(pool(db.url())))
        .await
        .unwrap();
    let path = format!("/api/memories/{MEMORY}");
    let (status, initial) = get(&family, &path).await;
    assert_eq!(status, axum::http::StatusCode::OK);
    assert_eq!(initial["surfaced_count"], 0);
    let rows = family
        .similarity_probe_fixture(PROJECT, "Corpus", Some("ordinary rationale"))
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], MEMORY);
    let (status, after) = get(&family, &path).await;
    assert_eq!(status, axum::http::StatusCode::OK);
    assert_eq!(after["surfaced_count"], initial["surfaced_count"]);
    assert_eq!(after["last_surfaced_at"], initial["last_surfaced_at"]);
    assert_eq!(after["access_count"], initial["access_count"]);
}

const LIST_PROJECT: &str = "bcdd14b7-21d7-582b-97fc-8330f621dabb";
const SEARCH_PROJECT: &str = "dc9e56ee-44a1-5a16-92fe-fc27ddff5c64";
const STATS_PROJECT: &str = "49d30535-8d20-54d1-a29f-fa377f570374";
const STATS_FAULT_PROJECT: &str = "dabfd543-dcae-557f-a469-e86dedc6628d";
const LIST_FAULT_PROJECT: &str = "cd957bc1-a7c7-5938-a9ee-d871962db03f";
const SEARCH_FAULT_PROJECT: &str = "6f464fab-b60f-596a-8dd8-a3a725ee7705";

macro_rules! corpus {
    ($name:literal) => {
        include_str!(concat!(
            "../../../tests/contracts/v3/memory_mcp_",
            $name,
            ".json"
        ))
    };
}

macro_rules! seed {
    ($name:literal) => {
        include_str!(concat!(
            "../../../tests/contracts/v3/seeds/memory_mcp_",
            $name,
            ".sql"
        ))
    };
}

async fn case_pair(
    family: &MemoryFamily,
    project: &str,
    fixture: &str,
    redacted: bool,
) -> (Value, Value, Value) {
    let fixture: Value = serde_json::from_str(fixture).unwrap();
    let invocation = &fixture["invocation"];
    let actual = family
        .read_tool_fixture(
            invocation["tool"].as_str().unwrap(),
            Some(project),
            invocation["arguments"].clone(),
        )
        .await
        .unwrap();
    let mut expected = fixture["response"].clone();
    if let Some(fields) = expected.as_object_mut().unwrap().remove("result") {
        expected
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
    }
    if redacted {
        assert_eq!(expected["success"], false);
        expected["error"] = json!("Internal server error");
    }
    (actual, expected, fixture["name"].clone())
}

#[tokio::test]
async fn plain_list_and_search_match_python() {
    let db = database(false).await;
    execute(&db, format!(
        "INSERT INTO projects (id,name) VALUES ('{LIST_PROJECT}','list'), ('{SEARCH_PROJECT}','search');\n{}",
        seed!("list_memories_ok"),
    )).await;
    let family = MemoryFamily::record_fixture();
    RouteFamily::<()>::start(&family, &context(pool(db.url())))
        .await
        .unwrap();
    for (project, fixture) in [
        (LIST_PROJECT, corpus!("list_memories_ok")),
        (SEARCH_PROJECT, corpus!("search_memories_ok")),
        (LIST_PROJECT, corpus!("list_memories_invalid_type")),
        (SEARCH_PROJECT, corpus!("search_memories_invalid_type")),
    ] {
        let (actual, expected, name) = case_pair(&family, project, fixture, false).await;
        assert_eq!(actual, expected, "{name}");
    }
}

#[tokio::test]
async fn plain_stats_match_python() {
    let db = database(false).await;
    execute(
        &db,
        format!(
            "INSERT INTO projects (id,name) VALUES ('{STATS_PROJECT}','stats');\n{}",
            seed!("memory_stats_ok"),
        ),
    )
    .await;
    let family = MemoryFamily::record_fixture();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let stub = Router::new().route(
        "/collections/{collection}/points/count",
        post(|Json(request): Json<Value>| async move {
            assert_eq!(request["exact"], true);
            Json(json!({"result":{"count":0},"status":"ok","time":0.0}))
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, stub).await.unwrap() });
    let epoch = serving_epoch(
        &db,
        &format!("http://{addr}/v1"),
        json!({
            "databases.qdrant.url": format!("http://{addr}")
        }),
    )
    .await;
    RouteFamily::<()>::start(&family, &context_with_config(pool(db.url()), epoch))
        .await
        .unwrap();
    let (actual, expected, name) =
        case_pair(&family, STATS_PROJECT, corpus!("memory_stats_ok"), false).await;
    assert_eq!(actual, expected, "{name}");
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn stats_without_project_count_all_active_memories() {
    let db = database(false).await;
    execute(
        &db,
        format!(
            "INSERT INTO projects (id,name) VALUES ('{STATS_PROJECT}','stats'), ('{LIST_PROJECT}','list');
             INSERT INTO memories (id,project_id,memory_type,content,created_at,deleted_at) VALUES
             (gen_random_uuid(),'{STATS_PROJECT}','fact','recent active',now(),NULL),
             (gen_random_uuid(),'{LIST_PROJECT}','pattern','older active',now() - interval '2 days',NULL),
             (gen_random_uuid(),'{LIST_PROJECT}','fact','archived',now(),now());"
        ),
    )
    .await;
    let family = MemoryFamily::record_fixture();
    RouteFamily::<()>::start(&family, &context(pool(db.url())))
        .await
        .unwrap();

    // An empty context id is no project in Python's `get_current_project_id`.
    let mut actual = Vec::new();
    for project in [None, Some("")] {
        let reply = family
            .read_tool_fixture("memory_stats", project, json!({}))
            .await;
        actual.push((project, reply));
    }
    let all = Some(json!({"success":true,"stats":{
        "total_count":2,"by_type":{"fact":1,"pattern":1},"recent_count":1,"project_id":null
    }}));
    assert_eq!(actual, [(None, all.clone()), (Some(""), all)]);
}

#[tokio::test]
async fn plain_read_faults_are_redacted() {
    let db = database(false).await;
    execute(&db, format!(
        "INSERT INTO projects (id,name) VALUES ('{STATS_FAULT_PROJECT}','stats'), ('{LIST_FAULT_PROJECT}','list'), ('{SEARCH_FAULT_PROJECT}','search');\n{}\n{}\n{}",
        seed!("memory_stats_unreadable_timestamp"),
        seed!("list_memories_internal_error"),
        seed!("search_memories_internal_error"),
    )).await;
    let family = MemoryFamily::record_fixture();
    RouteFamily::<()>::start(&family, &context(pool(db.url())))
        .await
        .unwrap();
    for (project, fixture) in [
        (
            STATS_FAULT_PROJECT,
            corpus!("memory_stats_unreadable_timestamp"),
        ),
        (LIST_FAULT_PROJECT, corpus!("list_memories_internal_error")),
        (
            SEARCH_FAULT_PROJECT,
            corpus!("search_memories_internal_error"),
        ),
    ] {
        let (actual, expected, name) = case_pair(&family, project, fixture, true).await;
        assert_eq!(actual, expected, "{name}");
    }
}

#[tokio::test]
async fn tags_filter_before_limiting_plain_reads() {
    let db = database(false).await;
    execute(&db, format!(r#"
        INSERT INTO projects (id,name) VALUES ('{LIST_PROJECT}','list');
        INSERT INTO memories (id,project_id,memory_type,content,tags,created_at,updated_at)
        VALUES
            (gen_random_uuid(),'{LIST_PROJECT}','fact','matching','["alpha","beta","r"]','2026-01-01','2026-01-01'),
            (gen_random_uuid(),'{LIST_PROJECT}','fact','not all','["alpha","r"]','2026-01-02','2026-01-02'),
            (gen_random_uuid(),'{LIST_PROJECT}','fact','not any','["alpha","beta"]','2026-01-03','2026-01-03'),
            (gen_random_uuid(),'{LIST_PROJECT}','fact','excluded','["alpha","beta","r","x"]','2026-01-04','2026-01-04');
    "#)).await;
    let family = MemoryFamily::record_fixture();
    RouteFamily::<()>::start(&family, &context(pool(db.url())))
        .await
        .unwrap();
    for tool in ["list_memories", "search_memories"] {
        let result = family
            .read_tool_fixture(
                tool,
                Some(LIST_PROJECT),
                json!({
                    "tags_all":["alpha","beta"],"tags_any":["r","s"],"tags_none":["x"],"limit":1
                }),
            )
            .await
            .unwrap();
        assert_eq!(result["success"], true, "{tool}");
        let hits = result["memories"].as_array().unwrap();
        assert_eq!(hits.len(), 1, "{tool}");
        assert_eq!(hits[0]["content"], "matching", "{tool}");
        assert_eq!(hits[0]["type"], "fact", "{tool}");
        assert!(hits[0].get("memory_type").is_none(), "{tool}");
        if tool == "search_memories" {
            let mut keys = hits[0]
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>();
            keys.sort_unstable();
            assert_eq!(
                keys,
                [
                    "collapsed_duplicates",
                    "content",
                    "created_at",
                    "created_by_agent",
                    "graph_confidence",
                    "id",
                    "is_global",
                    "project_id",
                    "ranking_mode",
                    "ranking_score",
                    "rationale",
                    "raw_semantic_score",
                    "search_via",
                    "similarity",
                    "source_task_id",
                    "tags",
                    "temporal_decay_factor",
                    "type",
                    "undecayed_similarity",
                    "updated_at",
                ]
            );
            assert_eq!(
                result["diagnostics"],
                json!({
                    "candidates_considered":1,"returned":1,"threshold":0.0,
                    "threshold_axis":"undecayed_similarity","score_range":null
                })
            );
            for field in [
                "similarity",
                "undecayed_similarity",
                "search_via",
                "ranking_score",
                "raw_semantic_score",
                "temporal_decay_factor",
                "graph_confidence",
                "ranking_mode",
                "collapsed_duplicates",
            ] {
                assert_eq!(hits[0][field], Value::Null, "{field}");
            }
        }
    }
}

/// `gobby_core::project::PERSONAL_PROJECT_ID`, Python's `get_current_project_id() or
/// PERSONAL_PROJECT_ID` fallback for list and search.
const PERSONAL: &str = "00000000-0000-0000-0000-000000060887";
const PERSONAL_ROW: &str = "00000000-0000-4000-8000-0000000060a1";
const ELSEWHERE_ROW: &str = "00000000-0000-4000-8000-0000000060a2";

fn ids(reply: &Value) -> Vec<String> {
    reply["memories"]
        .as_array()
        .unwrap_or_else(|| panic!("memories in {reply}"))
        .iter()
        .map(|row| row["id"].as_str().expect("a row id").to_owned())
        .collect()
}

#[tokio::test]
async fn list_and_search_without_project_use_personal() {
    let db = database(false).await;
    execute(
        &db,
        format!(
            "INSERT INTO projects (id,name) VALUES ('{PERSONAL}','personal') ON CONFLICT (id) DO NOTHING;
             INSERT INTO projects (id,name) VALUES ('{LIST_PROJECT}','list');
             INSERT INTO memories (id,project_id,memory_type,content,created_at) VALUES
             ('{PERSONAL_ROW}','{PERSONAL}','fact','Fallback marker personal',now()),
             ('{ELSEWHERE_ROW}','{LIST_PROJECT}','fact','Fallback marker elsewhere',now());"
        ),
    )
    .await;
    let family = MemoryFamily::record_fixture();
    RouteFamily::<()>::start(&family, &context(pool(db.url())))
        .await
        .unwrap();
    // Every tool and context outcome is collected first, so one failing case hides no other.
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (tool, arguments) in [
        ("list_memories", json!({})),
        ("search_memories", json!({"query": "Fallback marker"})),
    ] {
        let personal = family
            .read_tool_fixture(tool, Some(PERSONAL), arguments.clone())
            .await;
        let personal_ids = personal.as_ref().map(ids);
        actual.push((tool, "Some(PERSONAL) ids", json!(personal_ids)));
        expected.push((tool, "Some(PERSONAL) ids", json!([PERSONAL_ROW])));
        for (context, project) in [("None", None), ("Some(\"\")", Some(""))] {
            let reply = family
                .read_tool_fixture(tool, project, arguments.clone())
                .await;
            actual.push((tool, context, json!(reply)));
            expected.push((tool, context, json!(personal)));
        }
        let elsewhere = family
            .read_tool_fixture(tool, Some(LIST_PROJECT), arguments.clone())
            .await;
        actual.push((
            tool,
            "Some(LIST_PROJECT) ids",
            json!(elsewhere.as_ref().map(ids)),
        ));
        expected.push((tool, "Some(LIST_PROJECT) ids", json!([ELSEWHERE_ROW])));
    }
    assert_eq!(actual, expected);
}
