//! HTTP mutation parity and authoritative storage checks against isolated PostgreSQL.

use super::*;
use axum::http::Method;
use axum::{
    Json, Router,
    extract::Path as RoutePath,
    middleware::{Next, from_fn},
    response::IntoResponse,
    routing::{get as route_get, post, put},
};
use gobby_core::admission::{ADMISSION_UNAVAILABLE, Refusal};
use gobby_core::config::EmbeddingConfig;
use gobby_core::embedding_generation::{
    CapturedEmbeddingConfig, EmbeddingGenerationSnapshot, EmbeddingGenerationState,
    EmbeddingServingLease, EmbeddingServingSlot, serving_binding,
};
use gobby_core::mcp::{ToolCaller, ToolContext};
use gobby_core::project_fence::ProjectWriteFence;
use gobby_memory::RestoreFixtureError;
use std::{collections::HashMap, path::Path, process::Command, sync::Mutex, time::Duration};
use tokio::{
    io::{AsyncWriteExt, BufReader},
    net::TcpListener,
    sync::Notify,
    time::timeout,
};

const CREATE: &str = include_str!("../../../tests/contracts/v3/memory_create_ok.json");
const UPDATE: &str = include_str!("../../../tests/contracts/v3/memory_update_ok.json");
const DELETE: &str = include_str!("../../../tests/contracts/v3/memory_delete_ok.json");
const RESTORE: &str = include_str!("../../../tests/contracts/v3/memory_restore_ok.json");
const PROMOTE: &str = include_str!("../../../tests/contracts/v3/memory_promote_ok.json");
const DEMOTE: &str = include_str!("../../../tests/contracts/v3/memory_demote_ok.json");
const MOVE: &str = include_str!("../../../tests/contracts/v3/memory_move_ok.json");
const CREATE_ERROR: &str =
    include_str!("../../../tests/contracts/v3/memory_create_internal_error.json");
const OTHER_PROJECT: &str = "00000000-0000-0000-0000-000000060887";
const AGENT_SESSION: &str = "00000000-0000-4000-8000-000000000a01";
// The lock key shared by Python create and the native restore transaction.
const PROJECTION_FENCE: i64 = 4_607_187_217_790_855_201;
const WRITE_BUDGET: Duration = Duration::from_secs(5);
const ORACLE_STARTUP_BUDGET: Duration = Duration::from_secs(60);
const STAGED_COLLECTION: &str = "memories@4-abcdef01";

async fn write_request(db: &RunDatabase, request: &Value, caller: Caller) -> (StatusCode, Value) {
    let family = MemoryFamily::record_fixture();
    let family: &dyn RouteFamily<()> = &family;
    family.start(&context(pool(db.url()))).await.unwrap();
    write_on(family, request, caller).await
}

async fn write_on(
    family: &dyn RouteFamily<()>,
    request: &Value,
    caller: Caller,
) -> (StatusCode, Value) {
    write_as(family, request, Some(Admission::Admitted(caller))).await
}

/// Sends `request` with `admission` attached, or with none.
async fn write_as(
    family: &dyn RouteFamily<()>,
    request: &Value,
    admission: Option<Admission>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(
            request["method"]
                .as_str()
                .unwrap()
                .parse::<Method>()
                .unwrap(),
        )
        .uri(request["path"].as_str().unwrap())
        .header("content-type", "application/json");
    if let Some(admission) = admission {
        builder = builder.extension(admission);
    }
    let request = builder
        .body(if request["body"].is_null() {
            Body::empty()
        } else {
            Body::from(request["body"].to_string())
        })
        .unwrap();
    let (parts, body) = family.router().oneshot(request).await.unwrap().into_parts();
    let bytes = to_bytes(body, usize::MAX).await.unwrap();
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (parts.status, body)
}

pub(super) async fn memory_rows(db: &RunDatabase) -> Vec<Value> {
    let url = db.url().to_owned();
    tokio::task::spawn_blocking(move || {
        connect_readwrite_without_grant(&url)
            .unwrap()
            .query("SELECT to_jsonb(m)::text FROM memories m ORDER BY id", &[])
            .unwrap()
            .iter()
            .map(|row| serde_json::from_str(row.get::<_, &str>(0)).unwrap())
            .collect()
    })
    .await
    .unwrap()
}

async fn write_database() -> RunDatabase {
    let db = database(false).await;
    execute(
        &db,
        format!(
            "INSERT INTO projects (id, name) VALUES
             ('{PROJECT}', 'memory corpus source'),
             ('{OTHER_PROJECT}', 'memory corpus destination')
             ON CONFLICT (id) DO NOTHING"
        ),
    )
    .await;
    db
}

pub(super) async fn projection_changes(db: &RunDatabase) -> Vec<(String, bool)> {
    let url = db.url().to_owned();
    tokio::task::spawn_blocking(move || {
        connect_readwrite_without_grant(&url)
            .unwrap()
            .query(
                "SELECT source_id::text, is_tombstone FROM embedding_projection_changes
                 WHERE source_kind = 'memory' ORDER BY sequence",
                &[],
            )
            .unwrap()
            .iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect()
    })
    .await
    .unwrap()
}

fn normalize_timestamps(body: &mut Value, expected: &Value) {
    for key in ["created_at", "updated_at", "last_dreamed_at"] {
        if expected[key] == "@ts@" {
            let actual = body[key].as_str().expect("mutation returned a timestamp");
            assert!(
                actual.contains('T') && (actual.ends_with('Z') || actual.ends_with("+00:00")),
                "invalid UTC timestamp {key} {actual}"
            );
            body[key] = json!("@ts@");
        }
    }
}

type WriteReply = (StatusCode, Value);

async fn write_corpus(db: RunDatabase, source: &str) -> (WriteReply, WriteReply) {
    let db = Arc::new(db);
    let fixture: Value = serde_json::from_str(source).unwrap();
    let transport = projection_transport(Arc::clone(&db)).await;
    let graph = if fixture["request"]["method"] == "DELETE" {
        Some(graph_transport().await)
    } else {
        None
    };
    let epoch = write_epoch(&db, &transport, graph.as_ref()).await;
    if graph.is_some() {
        stage_projection_target(&db).await;
    }
    let family = MemoryFamily::record_fixture();
    let family: &dyn RouteFamily<()> = &family;
    let (context, _) = projection_context(pool(db.url()), epoch, transport.embedding_base()).await;
    family.start(&context).await.unwrap();
    let (status, mut body) = write_on(family, &fixture["request"], Caller::BreakGlass).await;
    let expected = (
        StatusCode::from_u16(fixture["response"]["status"].as_u64().unwrap() as u16).unwrap(),
        fixture["response"]["body"].clone(),
    );
    if status == expected.0 {
        normalize_timestamps(&mut body, &expected.1);
        if body == expected.1 {
            assert_committed_delta(&db, &body).await;
            let id = body["id"].as_str().unwrap();
            if let Some(graph) = &graph {
                assert_removed_projections(&transport, graph, id);
            } else {
                assert!(
                    transport.writes.lock().unwrap().iter().any(|write| {
                        let point = &write.body["points"][0];
                        write.action == "upsert"
                            && point["id"] == id
                            && point["payload"]["project_id"] == body["project_id"]
                    }),
                    "successful memory reconciliation must write the vector for {id} under its project"
                );
            }
        }
    }
    ((status, body), expected)
}

async fn assert_committed_delta(db: &RunDatabase, body: &Value) {
    let rows = memory_rows(db).await;
    let stored = rows.iter().find(|row| row["id"] == body["id"]);
    let deleted = body["deleted"] == true;
    assert_eq!(
        projection_changes(db).await,
        vec![(body["id"].as_str().unwrap().to_owned(), deleted)],
        "the authoritative mutation records its projection change"
    );
    if deleted {
        assert!(stored.is_none(), "DELETE must remove the authoritative row");
    } else {
        let stored = stored.expect("successful mutation must persist its memory");
        for column in [
            "content",
            "project_id",
            "is_global",
            "rationale",
            "deleted_at",
            "dream_action",
            "vector_needs_reindex",
        ] {
            assert_eq!(stored[column], body[column], "persisted column {column}");
        }
    }
}

#[tokio::test]
async fn create_matches_python() {
    let db = write_database().await;
    let (actual, expected) = write_corpus(db, CREATE).await;
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn update_matches_python() {
    let db = write_database().await;
    execute(
        &db,
        include_str!("../../../tests/contracts/v3/seeds/memory_update_ok.sql").to_owned(),
    )
    .await;
    let (actual, expected) = write_corpus(db, UPDATE).await;
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn delete_matches_python() {
    let db = write_database().await;
    execute(
        &db,
        include_str!("../../../tests/contracts/v3/seeds/memory_delete_ok.sql").to_owned(),
    )
    .await;
    let (actual, expected) = write_corpus(db, DELETE).await;
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn restore_matches_python() {
    let db = write_database().await;
    execute(
        &db,
        include_str!("../../../tests/contracts/v3/seeds/memory_restore_ok.sql").to_owned(),
    )
    .await;
    let (actual, expected) = write_corpus(db, RESTORE).await;
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn promote_matches_python() {
    let db = write_database().await;
    execute(
        &db,
        include_str!("../../../tests/contracts/v3/seeds/memory_promote_ok.sql").to_owned(),
    )
    .await;
    let (actual, expected) = write_corpus(db, PROMOTE).await;
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn demote_matches_python() {
    let db = write_database().await;
    execute(
        &db,
        include_str!("../../../tests/contracts/v3/seeds/memory_demote_ok.sql").to_owned(),
    )
    .await;
    let (actual, expected) = write_corpus(db, DEMOTE).await;
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn move_matches_python() {
    let db = write_database().await;
    execute(
        &db,
        include_str!("../../../tests/contracts/v3/seeds/memory_move_ok.sql").to_owned(),
    )
    .await;
    let (actual, expected) = write_corpus(db, MOVE).await;
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn unexpected_write_errors_are_safe_and_waived() {
    let db = database(false).await;
    execute(
        &db,
        include_str!("../../../tests/contracts/v3/seeds/memory_create_internal_error.sql")
            .to_owned(),
    )
    .await;
    let fixture: Value = serde_json::from_str(CREATE_ERROR).unwrap();
    let before = memory_rows(&db).await;
    assert_eq!(
        write_request(&db, &fixture["request"], Caller::BreakGlass).await,
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"detail": "Internal server error"})
        ),
    );
    assert_eq!(memory_rows(&db).await, before);
    assert!(projection_changes(&db).await.is_empty());
}

#[tokio::test]
async fn projection_append_failure_rolls_back_create() {
    let db = write_database().await;
    execute(
        &db,
        "CREATE FUNCTION reject_memory_journal() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'test journal failure'; END; $$;
         CREATE TRIGGER reject_memory_journal BEFORE INSERT ON embedding_projection_changes
         FOR EACH ROW WHEN (NEW.source_kind = 'memory') EXECUTE FUNCTION reject_memory_journal();"
            .to_owned(),
    )
    .await;
    let fixture: Value = serde_json::from_str(CREATE).unwrap();
    assert_eq!(
        write_request(&db, &fixture["request"], Caller::BreakGlass).await,
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"detail": "Internal server error"})
        ),
    );
    assert!(memory_rows(&db).await.is_empty());
    assert!(projection_changes(&db).await.is_empty());
}

#[tokio::test]
async fn create_policy_matches_python() {
    let db = write_database().await;
    let fixture: Value = serde_json::from_str(CREATE).unwrap();
    let mut request = fixture["request"].clone();
    let (status, first) = write_request(&db, &request, Caller::BreakGlass).await;
    assert_eq!(status, StatusCode::CREATED);
    let rows = memory_rows(&db).await;
    let expected = first["content"].as_str().unwrap();
    request["body"]["content"] = json!(format!("  {expected}  "));
    let (status, duplicate) = write_request(&db, &request, Caller::BreakGlass).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(duplicate["id"], first["id"]);
    assert_eq!(duplicate["content"], expected);
    assert_eq!(memory_rows(&db).await, rows);
    assert_eq!(
        projection_changes(&db).await,
        vec![(first["id"].as_str().unwrap().to_owned(), false)],
    );
}

#[tokio::test]
async fn create_supersedes_and_purges_the_hidden_memory() {
    let db = Arc::new(database(true).await);
    let transport = projection_transport(Arc::clone(&db)).await;
    let graph = graph_transport().await;
    let epoch = write_epoch(&db, &transport, Some(&graph)).await;
    stage_projection_target(&db).await;
    let (context, _) = projection_context(pool(db.url()), epoch, transport.embedding_base()).await;
    let family = MemoryFamily::record_fixture();
    let family: &dyn RouteFamily<()> = &family;
    family.start(&context).await.unwrap();

    let fixture: Value = serde_json::from_str(CREATE).unwrap();
    let mut request = fixture["request"].clone();
    request["body"]["supersedes"] = json!([MEMORY]);
    let (status, created) = write_on(family, &request, Caller::BreakGlass).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(created["id"], fixture["response"]["body"]["id"]);
    assert_eq!(created["tags"], json!([format!("supersedes:{MEMORY}")]));
    let rows = memory_rows(&db).await;
    let hidden = rows
        .iter()
        .find(|row| row["id"] == MEMORY)
        .expect("supersession preserves the historical row");
    assert!(!hidden["deleted_at"].is_null());
    assert_eq!(hidden["dream_action"], "delete");
    let id = created["id"].as_str().unwrap();
    assert_eq!(
        projection_changes(&db).await,
        vec![(id.to_owned(), false), (MEMORY.to_owned(), true)]
    );
    assert_removed_projections(&transport, &graph, MEMORY);
}

/// Python's write permissions per caller class on the 7 record writes: an operator class
/// writes, and every other class is refused before any row, journal entry or derived store
/// changes. An agent and a managed browser are refused outright, as Python refuses them.
#[tokio::test]
async fn mutation_refusals_keep_rows_and_derived_stores_unchanged() {
    let db = Arc::new(write_database().await);
    execute(
        &db,
        include_str!("../../../tests/contracts/v3/seeds/memory_update_ok.sql").to_owned(),
    )
    .await;
    let update: Value = serde_json::from_str(UPDATE).unwrap();
    let create: Value = serde_json::from_str(CREATE).unwrap();
    let before = memory_rows(&db).await;
    let journal = projection_changes(&db).await;
    let transport = projection_transport(Arc::clone(&db)).await;
    let graph = graph_transport().await;
    let epoch = write_epoch(&db, &transport, Some(&graph)).await;
    let family = MemoryFamily::record_fixture();
    let family: &dyn RouteFamily<()> = &family;
    let (context, _) = projection_context(pool(db.url()), epoch, transport.embedding_base()).await;
    family.start(&context).await.unwrap();

    let path = update["request"]["path"].as_str().unwrap();
    let mutations = [
        create["request"].clone(),
        update["request"].clone(),
        json!({"method": "DELETE", "path": path}),
        json!({"method": "POST", "path": format!("{path}/restore")}),
        json!({"method": "POST", "path": format!("{path}/promote")}),
        json!({"method": "POST", "path": format!("{path}/demote")}),
        json!({"method": "POST", "path": format!("{path}/move"), "body": {"new_project_id": OTHER_PROJECT}}),
    ];
    let forbidden = (
        StatusCode::FORBIDDEN,
        json!({"detail": "Caller cannot write outside its project or session"}),
    );
    let rejected = Refusal::new(StatusCode::UNAUTHORIZED, Some("invalid_token"));
    let refusal_body = |refusal: Refusal| async move {
        let response = refusal.into_response();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice::<Value>(&bytes).unwrap())
    };
    let mut refused: Vec<(&str, Option<Admission>, (StatusCode, Value))> = vec![
        (
            "unauthenticated",
            Some(Admission::Unauthenticated),
            (
                StatusCode::UNAUTHORIZED,
                json!({"detail": "Authentication required"}),
            ),
        ),
        (
            "rejected",
            Some(Admission::Rejected(rejected.clone())),
            refusal_body(rejected).await,
        ),
        (
            "managed browser",
            Some(super::admission::managed_browser()),
            forbidden.clone(),
        ),
        (
            "no admission",
            None,
            refusal_body(Refusal::new(
                StatusCode::SERVICE_UNAVAILABLE,
                Some(ADMISSION_UNAVAILABLE),
            ))
            .await,
        ),
    ];
    for (name, admission) in super::admission::refused_readers() {
        refused.push((name, admission, forbidden.clone()));
    }
    for (name, admission, expected) in &refused {
        for request in &mutations {
            assert_eq!(
                write_as(family, request, admission.clone()).await,
                *expected,
                "{name} is refused {request}"
            );
        }
    }
    assert_eq!(memory_rows(&db).await, before);
    assert_eq!(projection_changes(&db).await, journal);
    assert!(transport.writes.lock().unwrap().is_empty());
    assert!(graph.queries.lock().unwrap().is_empty());

    // The operator classes Python admits write; each create commits a row.
    for (name, admission) in [
        ("api key", super::admission::api_key()),
        ("browser", super::admission::browser()),
    ] {
        let mut request = create["request"].clone();
        request["body"]["content"] = json!(format!("Created by the {name} caller class."));
        let (status, body) = write_as(family, &request, Some(admission)).await;
        assert_eq!(status, StatusCode::CREATED, "{name} creates: {body}");
    }
    assert_eq!(memory_rows(&db).await.len(), before.len() + 2);
}

fn python_create(url: String, content: String, superseded: String) -> String {
    const SCRIPT: &str = r#"
import os
import sys
from tempfile import TemporaryDirectory

with TemporaryDirectory(prefix="memory-write-oracle-") as state:
    os.environ["GOBBY_HOME"] = state
    from gobby.storage.hub.postgres import PostgresHubDatabase
    from gobby.storage.memories import LocalMemoryManager

    database = PostgresHubDatabase(os.environ["DATABASE_URL"])
    try:
        result = LocalMemoryManager(database).create_memory(
            sys.argv[1], sys.argv[2], supersedes=[sys.argv[3]], source_type="user"
        )
        print(result.id)
    finally:
        database.close()
"#;
    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let output = Command::new("uv")
        .args(["run", "--no-sync", "python", "-c", SCRIPT])
        .args([&content, PROJECT, &superseded])
        .current_dir(&repository)
        .env("PYTHONPATH", repository.join("src"))
        .env("GOBBY_TEST_PROTECT", "1")
        .env("DATABASE_URL", url)
        .output()
        .expect("run real Python memory create");
    assert!(
        output.status.success(),
        "Python create failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

async fn projection_waiters(client: &tokio_postgres::Client) -> i64 {
    client
        .query_one(
            "SELECT count(*) FROM pg_locks holder JOIN pg_locks waiter
               USING (locktype, database, classid, objid, objsubid)
             WHERE holder.pid = pg_backend_pid() AND holder.locktype = 'advisory'
               AND holder.granted AND NOT waiter.granted",
            &[],
        )
        .await
        .unwrap()
        .get(0)
}

fn newer_backup_record(id: &str, content: &str) -> Value {
    json!({
        "id": id,
        "content": content,
        "type": "fact",
        "project_id": PROJECT,
        "source": "user",
        "is_global": false,
        "rationale": "native restore won",
        "tags": ["from-restore"],
        "created_at": "2026-01-01T00:00:00Z",
        "updated_at": "2100-01-01T00:00:00Z"
    })
}

#[tokio::test]
async fn restore_fixture_cannot_use_the_production_family() {
    let records = [newer_backup_record(MEMORY, "isolated record")];
    let production: &dyn RouteFamily<()> = &gobby_memory::MEMORY;
    let (parts, body) = Request::post("/api/memories")
        .body(Body::empty())
        .unwrap()
        .into_parts();
    assert!(!production.claims(&parts));
    let response = production
        .router()
        .oneshot(Request::from_parts(parts, body))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        gobby_memory::MEMORY.restore_upsert_fixture(&records).await,
        Err(RestoreFixtureError::Unavailable)
    );
    assert_eq!(
        MemoryFamily::record_fixture()
            .restore_upsert_fixture(&records)
            .await,
        Err(RestoreFixtureError::Unavailable)
    );
}

fn python_create_fixture() -> (String, String) {
    let fixture: Value = serde_json::from_str(CREATE).unwrap();
    let id = fixture["response"]["body"]["id"].as_str().unwrap();
    let content = fixture["request"]["body"]["content"].as_str().unwrap();
    (id.to_owned(), content.to_owned())
}

async fn overlap_python_create_and_restore<T: Send + 'static>(
    db: &Arc<RunDatabase>,
    python_content: &str,
    restore: impl Future<Output = T> + Send + 'static,
) -> (String, T) {
    let (client, connection) = tokio_postgres::connect(db.url(), tokio_postgres::NoTls)
        .await
        .unwrap();
    let connection = tokio::spawn(connection);
    client
        .query_one("SELECT pg_advisory_lock($1)", &[&PROJECTION_FENCE])
        .await
        .unwrap();

    let python_db = Arc::clone(db);
    let content = python_content.to_owned();
    let python = tokio::task::spawn_blocking(move || {
        python_create(python_db.url().to_owned(), content, MEMORY.into())
    });
    let python_waiting = tokio::time::timeout(ORACLE_STARTUP_BUDGET, async {
        while projection_waiters(&client).await != 1 && !python.is_finished() {
            tokio::task::yield_now().await;
        }
        projection_waiters(&client).await
    })
    .await;

    let native = tokio::spawn(restore);
    let writers_waiting = tokio::time::timeout(WRITE_BUDGET, async {
        while projection_waiters(&client).await != 2 && !native.is_finished() {
            tokio::task::yield_now().await;
        }
        projection_waiters(&client).await
    })
    .await;

    let released: bool = client
        .query_one("SELECT pg_advisory_unlock($1)", &[&PROJECTION_FENCE])
        .await
        .unwrap()
        .get(0);
    assert!(released);
    drop(client);
    connection.await.unwrap().unwrap();

    let (python, native) =
        tokio::time::timeout(WRITE_BUDGET, async { tokio::join!(python, native) })
            .await
            .expect("overlapping Python and Rust writers must both finish");
    assert_eq!(
        python_waiting.unwrap(),
        1,
        "Python waited on the shared fence"
    );
    assert_eq!(
        writers_waiting.unwrap(),
        2,
        "both writers waited on the same fence"
    );
    (python.unwrap(), native.unwrap())
}

#[tokio::test]
async fn python_create_and_native_restore_share_lock_order() {
    let db = Arc::new(database(true).await);
    let (python_id, python_content) = python_create_fixture();
    let family = MemoryFamily::record_fixture();
    RouteFamily::<()>::start(&family, &context(pool(db.url())))
        .await
        .unwrap();
    // Python processes a normal create plus its superseded ID. Restore receives
    // both IDs in reverse UUID order while Python is first in the lock queue.
    let records = [
        newer_backup_record(MEMORY, "restored superseded memory"),
        newer_backup_record(&python_id, "restored newly created memory"),
    ];
    let (created, native) = overlap_python_create_and_restore(&db, &python_content, async move {
        family.restore_upsert_fixture(&records).await
    })
    .await;
    assert_eq!(created, python_id, "Python create reached the real store");
    assert_eq!(native, Ok(2), "restore must commit both newer rows");

    let rows = memory_rows(&db).await;
    for (id, content) in [
        (MEMORY, "restored superseded memory"),
        (python_id.as_str(), "restored newly created memory"),
    ] {
        let row = rows.iter().find(|row| row["id"] == id).unwrap();
        assert_eq!(row["content"], content);
        assert_eq!(row["rationale"], "native restore won");
        assert!(row["deleted_at"].is_null());
    }
}

#[tokio::test]
async fn restore_after_newer_python_writer_preserves_latest() {
    let db = Arc::new(database(true).await);
    let (python_id, python_content) = python_create_fixture();
    let family = MemoryFamily::record_fixture();
    RouteFamily::<()>::start(&family, &context(pool(db.url())))
        .await
        .unwrap();

    // This ID is absent at the native pre-read and created by Python ahead of
    // the native writer on the fence. The other ID has a winning backup record.
    let mut stale = newer_backup_record(&python_id, "stale backup content");
    stale["created_at"] = json!("2000-01-01T00:00:00Z");
    stale["updated_at"] = json!("2000-01-01T00:00:00Z");
    let winning = newer_backup_record(MEMORY, "restored superseded memory");
    let backup = super::backup::BackupFile::new();
    let path = backup.path();
    std::fs::write(&path, format!("{winning}\n{stale}\n")).unwrap();

    let (created, native) = overlap_python_create_and_restore(&db, &python_content, async move {
        family.restore_file_fixture(&path).await
    })
    .await;
    assert_eq!(created, python_id);
    assert_eq!(
        native,
        Ok(2),
        "restore counts the row that lost after pre-read"
    );

    let rows = memory_rows(&db).await;
    let kept = rows.iter().find(|row| row["id"] == python_id).unwrap();
    assert_eq!(kept["content"], python_content);
    assert!(kept["rationale"].is_null());
    assert!(kept["deleted_at"].is_null());
    let restored = rows.iter().find(|row| row["id"] == MEMORY).unwrap();
    assert_eq!(restored["content"], "restored superseded memory");
    assert_eq!(restored["rationale"], "native restore won");
    assert!(restored["deleted_at"].is_null());
}

pub(super) struct ProjectionTransport {
    base: String,
    writes: Arc<Mutex<Vec<VectorWrite>>>,
    on_embed: Arc<Mutex<Option<EmbeddingEffect>>>,
    server: tokio::task::JoinHandle<()>,
}

struct VectorWrite {
    collection: String,
    action: String,
    body: Value,
}

impl ProjectionTransport {
    fn embedding_base(&self) -> String {
        format!("{}/v1", self.base)
    }

    fn park_embedding(&self) -> Arc<EmbeddingPause> {
        let pause = Arc::new(EmbeddingPause::default());
        *self.on_embed.lock().unwrap() = Some(EmbeddingEffect::Park(Arc::clone(&pause)));
        pause
    }
}

#[derive(Default)]
struct EmbeddingPause {
    entered: Notify,
    release: Notify,
}

enum EmbeddingEffect {
    WriteSql(String),
    Fence(Arc<EmbeddingServingLease>),
    Park(Arc<EmbeddingPause>),
}

impl Drop for ProjectionTransport {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn projection_transport(db: Arc<RunDatabase>) -> ProjectionTransport {
    projection_transport_with_collection(db, None).await
}

async fn projection_transport_with_collection(
    db: Arc<RunDatabase>,
    collection_only: Option<&'static str>,
) -> ProjectionTransport {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let writes = Arc::new(Mutex::new(Vec::new()));
    let on_embed = Arc::new(Mutex::new(None::<EmbeddingEffect>));
    let vectors = Router::new()
        .route(
            "/collections/{collection}",
            route_get(|| async {
                Json(json!({"result": {"config": {"params": {"vectors": {"size": 3, "distance": "Cosine"}}}}}))
            }),
        )
        .route(
            "/collections/{collection}/points",
            put({
                let writes = Arc::clone(&writes);
                move |RoutePath(collection): RoutePath<String>, Json(payload): Json<Value>| {
                    let writes = Arc::clone(&writes);
                    async move {
                        writes.lock().unwrap().push(VectorWrite {
                            collection,
                            action: "upsert".into(),
                            body: payload,
                        });
                        Json(json!({"result": {"status": "completed"}}))
                    }
                }
            }),
        )
        .route(
            "/collections/{collection}/points/search",
            post(|| async { Json(json!({"result": []})) }),
        )
        .route(
            "/collections/{collection}/points/count",
            post(
                |RoutePath(collection): RoutePath<String>, Json(request): Json<Value>| async move {
                    assert_eq!(collection, super::search::SERVING_COLLECTION);
                    assert_eq!(request, json!({"exact": true}));
                    Json(json!({"result": {"count": 7}, "status": "ok", "time": 0.0}))
                },
            ),
        )
        .route(
            "/collections/{collection}/points/{action}",
            post({
                let writes = Arc::clone(&writes);
                move |RoutePath((collection, action)): RoutePath<(String, String)>, Json(body): Json<Value>| {
                    let writes = Arc::clone(&writes);
                    async move {
                        assert!(matches!(action.as_str(), "payload" | "delete"));
                        let mut writes = writes.lock().unwrap();
                        if collection_only.is_some()
                            && action == "payload"
                            && !writes.iter().any(|write| {
                                write.collection == collection
                                    && write.action == "upsert"
                                    && write.body["points"][0]["id"] == body["points"][0]
                            })
                        {
                            return StatusCode::NOT_FOUND.into_response();
                        }
                        writes.push(VectorWrite { collection, action, body });
                        Json(json!({"result": {"status": "completed"}})).into_response()
                    }
                }
            }),
        );
    let vectors = if let Some(collection) = collection_only {
        vectors.route_layer(from_fn(
            move |RoutePath(params): RoutePath<HashMap<String, String>>,
                  request: axum::extract::Request,
                  next: Next| async move {
                if params.get("collection").map(String::as_str) != Some(collection) {
                    return StatusCode::NOT_FOUND.into_response();
                }
                next.run(request).await
            },
        ))
    } else {
        vectors
    };
    let app = vectors.route(
        "/v1/embeddings",
        post({
            let on_embed = Arc::clone(&on_embed);
            move || {
                let db = Arc::clone(&db);
                let effect = on_embed.lock().unwrap().take();
                async move {
                    match effect {
                        Some(EmbeddingEffect::WriteSql(sql)) => execute(&db, sql).await,
                        Some(EmbeddingEffect::Fence(lease)) => lease.fence(),
                        Some(EmbeddingEffect::Park(pause)) => {
                            pause.entered.notify_one();
                            pause.release.notified().await;
                        }
                        None => {}
                    }
                    Json(json!({"data": [{"index": 0, "embedding": [1.0, 0.0, 0.0]}]}))
                }
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    ProjectionTransport {
        base,
        writes,
        on_embed,
        server,
    }
}

async fn projection_context(
    pool: Arc<Pool>,
    epoch: ConfigEpoch,
    embedding_base: String,
) -> (FamilyContext, Arc<EmbeddingServingLease>) {
    let snapshot = EmbeddingGenerationSnapshot::read(&pool).await.unwrap();
    let binding = serving_binding(
        &snapshot,
        CapturedEmbeddingConfig {
            config: EmbeddingConfig {
                api_base: embedding_base,
                model: super::search::SERVING_MODEL.into(),
                api_key: None,
                query_prefix: Some("query: ".into()),
                timeout_seconds: WRITE_BUDGET.as_secs(),
            },
            dim: 3,
            revision: epoch.revision,
        },
        0,
    )
    .unwrap();
    let state = EmbeddingGenerationState::new(Arc::clone(&pool));
    let lease = Arc::new(state.prepare_serving_lease(
        AGENT_SESSION.parse().unwrap(),
        &binding,
        ORACLE_STARTUP_BUDGET,
        0,
    ));
    lease.activate().await.unwrap();
    let slot = Arc::new(EmbeddingServingSlot::default());
    let capture = slot.begin_retarget(&binding).unwrap();
    slot.publish_retarget(capture, binding, Arc::clone(&lease))
        .unwrap();
    let mut extensions = Extensions::new();
    extensions.insert_shared(slot);
    (context_with_extensions(pool, epoch, extensions), lease)
}

/// `write_corpus`'s projection context without a graph, shared with the MCP write parity
/// test: a won reindex reaches the fake Qdrant and clears `vector_needs_reindex`, as the
/// recorder's vector store did. Keep the transport alive for the family's lifetime.
pub(super) async fn vector_projection_context(
    db: &Arc<RunDatabase>,
) -> (FamilyContext, ProjectionTransport) {
    let transport = projection_transport(Arc::clone(db)).await;
    let epoch = write_epoch(db, &transport, None).await;
    let (context, _) = projection_context(pool(db.url()), epoch, transport.embedding_base()).await;
    (context, transport)
}

struct GraphTransport {
    port: u16,
    queries: Arc<Mutex<Vec<String>>>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for GraphTransport {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn graph_transport() -> GraphTransport {
    let graph = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = graph.local_addr().unwrap().port();
    let queries = Arc::new(Mutex::new(Vec::new()));
    let server = tokio::spawn({
        let queries = Arc::clone(&queries);
        async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                let (stream, _) = graph.accept().await.unwrap();
                let queries = Arc::clone(&queries);
                connections.spawn(async move {
                    let mut stream = BufReader::new(stream);
                    while let Some(args) =
                        super::search_graph_transport::read_redis_command(&mut stream).await
                    {
                        let reply = match args[0].as_str() {
                            "AUTH" | "CLIENT" => "+OK\r\n",
                            "PING" => "+PONG\r\n",
                            "GRAPH.QUERY" | "GRAPH.RO_QUERY" => {
                                queries.lock().unwrap().push(args[2].clone());
                                "*3\r\n*0\r\n*0\r\n*0\r\n"
                            }
                            other => panic!("unexpected fixture Falkor command {other}"),
                        };
                        stream.write_all(reply.as_bytes()).await.unwrap();
                    }
                });
            }
        }
    });
    GraphTransport {
        port,
        queries,
        server,
    }
}

async fn write_epoch(
    db: &RunDatabase,
    transport: &ProjectionTransport,
    graph: Option<&GraphTransport>,
) -> ConfigEpoch {
    let mut overrides = json!({"databases.qdrant.url": transport.base, "databases.falkordb.graph_search": graph.is_some()});
    if let Some(graph) = graph {
        overrides["databases.falkordb.enabled"] = json!(true);
        overrides["databases.falkordb.host"] = json!("127.0.0.1");
        overrides["databases.falkordb.port"] = json!(graph.port);
        overrides["databases.falkordb.password"] = json!("synthetic-fixture-password");
    }
    super::search::serving_epoch(db, &transport.embedding_base(), overrides).await
}

async fn stage_projection_target(db: &RunDatabase) {
    execute(
        db,
        format!(
            "INSERT INTO config_store (key, value, revision, is_secret) VALUES
             ('ai.embeddings.switch_run', '{{\"physical_names\":{{\"memories\":\"{STAGED_COLLECTION}\"}}}}', 12, TRUE)"
        ),
    )
    .await;
}

fn assert_graph_removal(graph: &GraphTransport, id: &str) {
    assert!(
        graph
            .queries
            .lock()
            .unwrap()
            .iter()
            .any(|query| { query.contains(id) && query.contains("DETACH DELETE") }),
        "the Falkor memory node for {id} must be detached and deleted"
    );
}

fn assert_removed_projections(transport: &ProjectionTransport, graph: &GraphTransport, id: &str) {
    let writes = transport.writes.lock().unwrap();
    let deleted: std::collections::BTreeSet<_> = writes
        .iter()
        .filter_map(|write| {
            (write.action == "delete"
                && write.body["points"]
                    .as_array()
                    .is_some_and(|points| points.iter().any(|point| point == id)))
            .then_some(write.collection.as_str())
        })
        .collect();
    assert_eq!(
        deleted,
        [
            "memories",
            super::search::SERVING_COLLECTION,
            STAGED_COLLECTION
        ]
        .into()
    );
    assert_graph_removal(graph, id);
}

#[tokio::test]
async fn managed_memory_writes_use_physical_collection_without_legacy_alias() {
    let db = Arc::new(write_database().await);
    let collection = super::search::SERVING_COLLECTION;
    let transport = projection_transport_with_collection(Arc::clone(&db), Some(collection)).await;
    assert_eq!(
        reqwest::get(format!("{}/collections/memories", transport.base))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    execute(
        &db,
        include_str!("../../../tests/contracts/v3/seeds/memory_restore_ok.sql").to_owned(),
    )
    .await;
    let epoch = write_epoch(&db, &transport, None).await;
    let (context, _lease) =
        projection_context(pool(db.url()), epoch, transport.embedding_base()).await;
    let family = MemoryFamily::record_fixture();
    let http: &dyn RouteFamily<()> = &family;
    http.start(&context).await.unwrap();

    let mut failures = Vec::new();
    let mut cursor = 0;
    let create: Value = serde_json::from_str(CREATE).unwrap();
    let (status, created) = write_on(http, &create["request"], Caller::BreakGlass).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    failures.extend(managed_write_failure(&db, &transport, &mut cursor, "create", &created).await);
    let id = created["id"].as_str().unwrap();
    let path = format!("/api/memories/{id}");
    let restore: Value = serde_json::from_str(RESTORE).unwrap();
    let promote = json!({"method": "POST", "path": format!("{path}/promote")});
    for (name, request) in [
        (
            "update",
            json!({"method": "PUT", "path": path, "body": {"content": "Updated managed memory."}}),
        ),
        ("restore", restore["request"].clone()),
        (
            "move",
            json!({"method": "POST", "path": format!("{path}/move"), "body": {"new_project_id": OTHER_PROJECT}}),
        ),
        ("promote", promote.clone()),
        (
            "demote",
            json!({"method": "POST", "path": format!("{path}/demote")}),
        ),
    ] {
        let (status, body) = write_on(http, &request, Caller::BreakGlass).await;
        assert_eq!(status, StatusCode::OK, "{name}: {body}");
        failures.extend(managed_write_failure(&db, &transport, &mut cursor, name, &body).await);
    }

    // Prepare the same point for a second demotion through MCP.
    let (status, body) = write_on(http, &promote, Caller::BreakGlass).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    cursor = transport.writes.lock().unwrap().len();
    let caller = ToolContext {
        project_id: Some(OTHER_PROJECT.into()),
        caller: Some(ToolCaller::ApiKey {
            user_id: AGENT_SESSION.into(),
        }),
        ..ToolContext::default()
    };
    let reply = family
        .write_tool_fixture(
            "demote_memory_from_global",
            &caller,
            json!({"memory_id": id}),
        )
        .await
        .unwrap();
    assert_eq!(reply["success"], true, "{reply}");
    failures.extend(
        managed_write_failure(&db, &transport, &mut cursor, "MCP demote", &reply["memory"]).await,
    );
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

async fn managed_write_failure(
    db: &RunDatabase,
    transport: &ProjectionTransport,
    cursor: &mut usize,
    operation: &str,
    reply: &Value,
) -> Option<String> {
    let id = reply["id"].as_str().unwrap();
    let rows = memory_rows(db).await;
    let stored = rows.iter().find(|row| row["id"] == id).unwrap();
    let writes = transport.writes.lock().unwrap();
    let points: Vec<_> = writes[*cursor..]
        .iter()
        .map(|write| {
            let point = &write.body["points"][0];
            let point_id = match write.action.as_str() {
                "upsert" => point["id"].as_str(),
                "payload" => point.as_str(),
                _ => None,
            };
            (write.collection.as_str(), point_id)
        })
        .collect();
    *cursor = writes.len();
    let returned = &reply["vector_needs_reindex"];
    let persisted = &stored["vector_needs_reindex"];
    if returned.as_bool() == Some(false)
        && persisted.as_bool() == Some(false)
        && points == [(super::search::SERVING_COLLECTION, Some(id))]
    {
        return None;
    }
    Some(format!(
        "{operation}: returned reindex={returned}, persisted reindex={persisted}, writes={points:?}"
    ))
}

#[tokio::test]
async fn fence_lease_and_dual_write() {
    let db = Arc::new(write_database().await);
    let transport = projection_transport(Arc::clone(&db)).await;
    let epoch = write_epoch(&db, &transport, None).await;
    stage_projection_target(&db).await;
    let family = MemoryFamily::record_fixture();
    let family: &dyn RouteFamily<()> = &family;
    let (context, lease) =
        projection_context(pool(db.url()), epoch, transport.embedding_base()).await;
    family.start(&context).await.unwrap();

    let fixture: Value = serde_json::from_str(CREATE).unwrap();
    let (status, created) = write_on(family, &fixture["request"], Caller::BreakGlass).await;
    assert_eq!(status, StatusCode::CREATED);
    let id = created["id"].as_str().unwrap();
    let collections: std::collections::BTreeSet<_> = transport
        .writes
        .lock()
        .unwrap()
        .iter()
        .filter(|write| write.action == "upsert" && write.body["points"][0]["id"] == id)
        .map(|write| write.collection.clone())
        .collect();
    assert_eq!(
        collections,
        [super::search::SERVING_COLLECTION, STAGED_COLLECTION]
            .map(str::to_owned)
            .into()
    );

    transport.writes.lock().unwrap().clear();
    *transport.on_embed.lock().unwrap() = Some(EmbeddingEffect::Fence(Arc::clone(&lease)));
    let request = json!({"method": "PUT", "path": format!("/api/memories/{id}"), "body": {"content": "Durable edit during a lease change"}});
    let (status, _) = write_on(family, &request, Caller::BreakGlass).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        transport.on_embed.lock().unwrap().is_none(),
        "the embedding stub fenced the live lease"
    );
    assert!(lease.assert_serving().is_err());
    assert!(
        transport.writes.lock().unwrap().is_empty(),
        "a lost serving lease prevents stale vector writes"
    );
    let rows = memory_rows(&db).await;
    assert_eq!(rows[0]["content"], "Durable edit during a lease change");
    assert_eq!(rows[0]["vector_needs_reindex"], true);
    assert_eq!(
        projection_changes(&db).await,
        vec![(id.to_owned(), false), (id.to_owned(), false)]
    );
}

#[tokio::test]
async fn purge_fence_blocks_vector_writes() {
    use tokio::sync::oneshot;

    let db = Arc::new(write_database().await);
    execute(
        &db,
        include_str!("../../../tests/contracts/v3/seeds/memory_update_ok.sql").to_owned(),
    )
    .await;
    let transport = projection_transport(Arc::clone(&db)).await;
    let graph = graph_transport().await;
    let epoch = write_epoch(&db, &transport, Some(&graph)).await;
    let (context, lease) =
        projection_context(pool(db.url()), epoch, transport.embedding_base()).await;
    let family = MemoryFamily::record_fixture();
    let family: &dyn RouteFamily<()> = &family;
    family.start(&context).await.unwrap();
    *transport.on_embed.lock().unwrap() = Some(EmbeddingEffect::Fence(Arc::clone(&lease)));

    let (acquired, holding) = oneshot::channel();
    let (release, released) = oneshot::channel();
    let purge_pool = pool(db.url());
    let fence = tokio::spawn(async move {
        ProjectWriteFence::new(purge_pool)
            .exclusive(PROJECT.parse().unwrap(), WRITE_BUDGET, async {
                acquired.send(()).unwrap();
                released.await.unwrap();
            })
            .await
    });
    holding.await.unwrap();
    let fixture: Value = serde_json::from_str(UPDATE).unwrap();
    let content_request = &fixture["request"];
    let (content_status, content) = write_on(family, content_request, Caller::BreakGlass).await;
    let mut payload_request = content_request.clone();
    payload_request["body"] = json!({"memory_type": "preference"});
    let (payload_status, payload) = write_on(family, &payload_request, Caller::BreakGlass).await;
    release.send(()).unwrap();
    fence.await.unwrap().unwrap();

    assert_eq!(
        content_status,
        StatusCode::OK,
        "purge permits the authoritative content edit"
    );
    assert_eq!(
        payload_status,
        StatusCode::OK,
        "purge permits the authoritative type edit"
    );
    assert_eq!(content["vector_needs_reindex"], true);
    assert_eq!(payload["vector_needs_reindex"], true);
    assert!(
        transport.writes.lock().unwrap().is_empty(),
        "purge refuses both vector upsert and payload update"
    );
    assert!(
        lease.assert_serving().is_ok(),
        "the fenced path never called embedding"
    );
    let id = content["id"].as_str().unwrap();
    assert_graph_removal(&graph, id);
    let rows = memory_rows(&db).await;
    assert_eq!(rows[0]["content"], content_request["body"]["content"]);
    assert_eq!(rows[0]["memory_type"], "preference");
    assert_eq!(rows[0]["vector_needs_reindex"], true);
    assert_eq!(
        projection_changes(&db).await,
        vec![(id.to_owned(), false), (id.to_owned(), false)]
    );
}

#[tokio::test]
async fn parked_embedding_leaves_both_pool_slots_free() {
    let db = Arc::new(write_database().await);
    let transport = projection_transport(Arc::clone(&db)).await;
    let epoch = write_epoch(&db, &transport, None).await;
    let pool = pool(db.url());
    let (context, _) =
        projection_context(Arc::clone(&pool), epoch, transport.embedding_base()).await;
    let family = MemoryFamily::record_fixture();
    let family: &dyn RouteFamily<()> = &family;
    family.start(&context).await.unwrap();

    let pause = transport.park_embedding();
    let fixture: Value = serde_json::from_str(CREATE).unwrap();
    let write = write_on(family, &fixture["request"], Caller::BreakGlass);
    tokio::pin!(write);
    tokio::select! {
        reply = &mut write => panic!("write finished before synthetic embedding: {reply:?}"),
        entered = timeout(WRITE_BUDGET, pause.entered.notified()) => {
            entered.expect("synthetic embedding is parked");
        }
    }
    let status = pool.status();
    let checked_out = status.size - status.available;
    pause.release.notify_one();
    let (status_code, memory) = timeout(WRITE_BUDGET, &mut write)
        .await
        .expect("projection settles after embedding is released");

    assert_eq!(status.max_size, 2);
    assert_eq!(status_code, StatusCode::CREATED);
    assert_eq!(memory["vector_needs_reindex"], false);
    let writes = transport.writes.lock().unwrap();
    assert_eq!(writes.len(), 1, "current projection writes once");
    assert_eq!(writes[0].action, "upsert");
    assert_eq!(writes[0].body["points"][0]["id"], memory["id"]);
    assert_eq!(
        checked_out, 0,
        "pending embedding must leave both native pool slots free"
    );
}

#[tokio::test]
async fn purge_admitted_during_embedding_excludes_vector_write() {
    let db = Arc::new(write_database().await);
    execute(
        &db,
        include_str!("../../../tests/contracts/v3/seeds/memory_update_ok.sql").to_owned(),
    )
    .await;
    let transport = projection_transport(Arc::clone(&db)).await;
    let epoch = write_epoch(&db, &transport, None).await;
    let (context, _) = projection_context(pool(db.url()), epoch, transport.embedding_base()).await;
    let family = MemoryFamily::record_fixture();
    let family: &dyn RouteFamily<()> = &family;
    family.start(&context).await.unwrap();

    let pause = transport.park_embedding();
    let fixture: Value = serde_json::from_str(UPDATE).unwrap();
    let write = write_on(family, &fixture["request"], Caller::BreakGlass);
    tokio::pin!(write);
    tokio::select! {
        reply = &mut write => panic!("write finished before synthetic embedding: {reply:?}"),
        entered = timeout(WRITE_BUDGET, pause.entered.notified()) => {
            entered.expect("synthetic embedding is parked");
        }
    }

    let fence = ProjectWriteFence::new(pool(db.url()));
    let guarded = fence
        .exclusive(PROJECT.parse().unwrap(), Duration::from_secs(1), async {
            pause.release.notify_one();
            timeout(WRITE_BUDGET, &mut write)
                .await
                .expect("native write settles while purge holds admission")
        })
        .await;
    if guarded.is_err() {
        // Drain the parked request even when the old projection prevents purge admission.
        pause.release.notify_one();
        timeout(WRITE_BUDGET, &mut write)
            .await
            .expect("projection settles after embedding is released");
    }
    let (status, memory) = guarded.expect("purge acquires admission during embedding");
    assert_eq!(status, StatusCode::OK);
    assert_eq!(memory["vector_needs_reindex"], true);
    assert_eq!(
        memory_rows(&db).await[0]["content"],
        fixture["request"]["body"]["content"]
    );
    assert!(transport.writes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn stale_projection_loses_to_newer_writes() {
    let db = Arc::new(write_database().await);
    let transport = projection_transport(Arc::clone(&db)).await;
    let epoch = super::search::serving_epoch(
        &db,
        &format!("{}/v1", transport.base),
        json!({"databases.qdrant.url": transport.base, "databases.falkordb.graph_search": false}),
    )
    .await;
    let family = MemoryFamily::record_fixture();
    let family: &dyn RouteFamily<()> = &family;
    let (context, _) =
        projection_context(pool(db.url()), epoch, format!("{}/v1", transport.base)).await;
    family.start(&context).await.unwrap();
    let fixture: Value = serde_json::from_str(CREATE).unwrap();
    // Change only rationale after the snapshot was taken. A guard that only
    // tracks content, row timestamps, and owner would clear the repair flag.
    *transport.on_embed.lock().unwrap() = Some(EmbeddingEffect::WriteSql(
        "UPDATE memories SET rationale = NULL".to_owned(),
    ));
    let (status, _) = write_on(family, &fixture["request"], Caller::BreakGlass).await;
    assert_eq!(status, StatusCode::CREATED);
    assert!(
        transport.on_embed.lock().unwrap().is_none(),
        "the new rationale arrived during projection"
    );
    let rows = memory_rows(&db).await;
    assert_eq!(rows.len(), 1);
    assert!(rows[0]["rationale"].is_null());
    assert_eq!(
        rows[0]["vector_needs_reindex"], true,
        "the stale projection cannot clear newer repair intent"
    );
    assert!(
        transport.writes.lock().unwrap().is_empty(),
        "the superseded rationale must never reach the vector store"
    );
}

#[tokio::test]
async fn null_rationale_clears_repair_after_indexing() {
    let db = Arc::new(write_database().await);
    execute(
        &db,
        include_str!("../../../tests/contracts/v3/seeds/memory_update_ok.sql").to_owned(),
    )
    .await;
    execute(&db, "UPDATE memories SET rationale = NULL".to_owned()).await;
    let transport = projection_transport(Arc::clone(&db)).await;
    let epoch = write_epoch(&db, &transport, None).await;
    let (context, _) = projection_context(pool(db.url()), epoch, transport.embedding_base()).await;
    let family = MemoryFamily::record_fixture();
    let family: &dyn RouteFamily<()> = &family;
    family.start(&context).await.unwrap();
    let fixture: Value = serde_json::from_str(UPDATE).unwrap();
    let (status, body) = write_on(family, &fixture["request"], Caller::BreakGlass).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["rationale"], Value::Null);
    assert_eq!(body["vector_needs_reindex"], false);
    let rows = memory_rows(&db).await;
    assert_eq!(rows.len(), 1);
    assert!(rows[0]["rationale"].is_null());
    assert_eq!(rows[0]["vector_needs_reindex"], false);
    assert!(
        transport.writes.lock().unwrap().iter().any(|write| {
            write.action == "upsert" && write.body["points"][0]["id"] == body["id"]
        })
    );
}

#[tokio::test]
async fn create_rejects_null_rationale_without_writes() {
    let db = Arc::new(write_database().await);
    let before = memory_rows(&db).await;
    let journal = projection_changes(&db).await;
    let transport = projection_transport(Arc::clone(&db)).await;
    let epoch = write_epoch(&db, &transport, None).await;
    let (context, _) = projection_context(pool(db.url()), epoch, transport.embedding_base()).await;
    let family = MemoryFamily::record_fixture();
    let family: &dyn RouteFamily<()> = &family;
    family.start(&context).await.unwrap();

    let fixture: Value = serde_json::from_str(CREATE).unwrap();
    let mut request = fixture["request"].clone();
    request["body"]["rationale"] = Value::Null;
    let (status, _) = write_on(family, &request, Caller::BreakGlass).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(memory_rows(&db).await, before);
    assert_eq!(projection_changes(&db).await, journal);
    assert!(transport.writes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn missing_serving_slot_keeps_durable_projection_intent() {
    let db = Arc::new(write_database().await);
    let transport = projection_transport(Arc::clone(&db)).await;
    let epoch = super::search::serving_epoch(
        &db,
        &format!("{}/v1", transport.base),
        json!({"databases.qdrant.url": transport.base, "databases.falkordb.graph_search": false}),
    )
    .await;
    let family = MemoryFamily::record_fixture();
    let family: &dyn RouteFamily<()> = &family;
    family
        .start(&context_with_config(pool(db.url()), epoch))
        .await
        .unwrap();
    let fixture: Value = serde_json::from_str(CREATE).unwrap();
    let (status, body) = write_on(family, &fixture["request"], Caller::BreakGlass).await;
    assert_eq!(status, StatusCode::CREATED);
    assert!(transport.writes.lock().unwrap().is_empty());
    let rows = memory_rows(&db).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["vector_needs_reindex"], true);
    assert_eq!(
        projection_changes(&db).await,
        vec![(body["id"].as_str().unwrap().to_owned(), false)]
    );
}
