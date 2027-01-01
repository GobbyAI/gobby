//! Write mark-due against Python's recorded results (src/gobby/memory/services/lifecycle.py:177-253).
//!
//! Each case runs one write on a fresh database seeded with the recorded rows, waits for the
//! background wake, and compares the rows left due with the rows Python marked. The vector
//! channel is a stand-in that replays Python's recorded vector hits; the keyword channel is
//! pg_search, and `mark_due_keyword_hits_match_pg_search` proves the recorded keyword hits
//! against it.

use std::{collections::BTreeSet, fs, sync::Arc};

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use futures_util::future::BoxFuture;
use gobby_core::{
    admission::{Admission, Caller},
    family::{ConfigEpoch, Extensions},
    mcp::{ToolCaller, ToolContext},
    route_family::RouteFamily,
};
use gobby_memory::{
    MemoryFamily,
    dream::{
        DreamScope, DreamStore, DreamSweepConfig, DreamVectorHits, DreamVectors,
        related_keyword_fixture,
    },
    mark_due::{MarkDue, MarkDueConfig},
};
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

use super::{
    backup::{BackupFile, upload_restore},
    connect_readwrite_without_grant, context, context_with_extensions, database, execute, pool,
};

const RECORDING: &str = include_str!("fixtures/mem4/mark_due.json");
/// The placeholder Python's recording uses for the memory the write stores.
const SUBJECT: &str = "00000000-0000-4000-8000-00000000ffff";
const USER: &str = "3a4d0e00-0000-4000-8000-0000000000a1";
const MACHINE: &str = "3a4d0e00-0000-4000-8000-0000000000b1";
/// The live row a restore overwrites in the `updated` case.
const RESTORED_OVER: &str = "3a4d0e00-0000-4000-8000-0000000000c1";
/// The new row a restore inserts in the `restored_old_anchor` case.
const RESTORED_NEW: &str = "3a4d0e00-0000-4000-8000-0000000000c2";
/// A recent stamp for rows a control case writes first, so that an implementation ignoring
/// the control would find older related rows to mark.
const RECENT: &str = "2026-11-01T00:00:00+00:00";

fn recording() -> Value {
    serde_json::from_str(RECORDING).expect("recorded mark-due cases")
}

fn text(value: &Value) -> &str {
    value.as_str().expect("recorded text")
}

/// Replays Python's recorded vector hits for any candidate.
struct RecordedVectors(Vec<(Uuid, f64)>);

impl DreamVectors for RecordedVectors {
    fn search<'a>(
        &'a self,
        candidates: &'a [Uuid],
        _scope: DreamScope,
        _limit: usize,
    ) -> BoxFuture<'a, Result<Vec<DreamVectorHits>, String>> {
        let hits = candidates
            .iter()
            .map(|&candidate| DreamVectorHits {
                candidate,
                matches: self.0.clone(),
            })
            .collect();
        Box::pin(async move { Ok(hits) })
    }
}

fn recorded_vectors(case: &Value) -> Option<Arc<dyn DreamVectors + Send + Sync>> {
    let hits = case["vectors"].as_array()?;
    let hits = hits
        .iter()
        .map(|hit| {
            (
                Uuid::parse_str(text(&hit[0])).expect("recorded vector id"),
                hit[1].as_f64().expect("recorded vector score"),
            )
        })
        .collect();
    Some(Arc::new(RecordedVectors(hits)))
}

fn seed_sql(recording: &Value) -> String {
    let mut projects: BTreeSet<&str> = BTreeSet::new();
    let mut rows = Vec::new();
    for row in recording["rows"].as_array().expect("recorded rows") {
        projects.insert(text(&row["project"]));
        let hidden = if row["hidden"].as_bool().unwrap_or(false) {
            format!("'{}'", text(&row["created_at"]))
        } else {
            "NULL".to_owned()
        };
        rows.push(format!(
            "('{}','{}',{},'{}','{}','user','[]'::jsonb,'Recorded row.','{}','{}',{hidden}, \
             '2026-11-15T00:00:00+00:00',0)",
            text(&row["id"]),
            text(&row["project"]),
            row["is_global"].as_bool().unwrap_or(false),
            text(&row["memory_type"]),
            text(&row["content"]),
            text(&row["created_at"]),
            text(&row["updated_at"]),
        ));
    }
    for case in recording["cases"].as_array().expect("recorded cases") {
        projects.insert(text(&case["project"]));
    }
    let projects: Vec<String> = projects
        .iter()
        .map(|id| format!("('{id}','mark-due case {id}')"))
        .collect();
    format!(
        "INSERT INTO projects (id, name) VALUES {};
         INSERT INTO memories (id, project_id, is_global, memory_type, content, source_type,
             tags, rationale, created_at, updated_at, deleted_at, last_dreamed_at,
             dream_due_version) VALUES {};",
        projects.join(","),
        rows.join(",")
    )
}

async fn started(db: &RunDatabase, mark_due: Option<Arc<MarkDue>>) -> MemoryFamily {
    let family = MemoryFamily::record_fixture();
    let context = match mark_due {
        Some(mark_due) => {
            let mut extensions = Extensions::new();
            extensions.insert_shared(mark_due);
            context_with_extensions(pool(db.url()), ConfigEpoch::unpublished(), extensions)
        }
        None => context(pool(db.url())),
    };
    RouteFamily::<()>::start(&family, &context)
        .await
        .expect("bind isolated mark-due fixture");
    family
}

fn operator(project: &str) -> ToolContext {
    ToolContext {
        project_id: Some(project.into()),
        caller: Some(ToolCaller::ApiKey {
            user_id: USER.into(),
        }),
        ..ToolContext::default()
    }
}

async fn create_tool(family: &MemoryFamily, case: &Value) -> Value {
    family
        .write_tool_fixture(
            "create_memory",
            &operator(text(&case["project"])),
            json!({
                "content": case["content"],
                "rationale": "Mark-due case.",
                "is_global": case["is_global"],
            }),
        )
        .await
        .expect("create_memory is a write tool")
}

async fn create_http(family: &MemoryFamily, case: &Value) -> (StatusCode, Value) {
    let family: &dyn RouteFamily<()> = family;
    let request = Request::post("/api/memories")
        .header("content-type", "application/json")
        .extension(Admission::Admitted(Caller::BreakGlass))
        .body(Body::from(
            json!({
                "content": case["content"],
                "rationale": "Mark-due case.",
                "project_id": case["project"],
            })
            .to_string(),
        ))
        .expect("valid create request");
    let (parts, body) = family
        .router()
        .oneshot(request)
        .await
        .expect("route create")
        .into_parts();
    let bytes = to_bytes(body, usize::MAX).await.expect("create body");
    (
        parts.status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn restore(family: &MemoryFamily, records: &[Value]) -> Result<usize, String> {
    let file = BackupFile::new();
    let lines: Vec<String> = records.iter().map(Value::to_string).collect();
    fs::write(file.path(), lines.join("\n") + "\n").expect("write restore file");
    family
        .restore_file_fixture(&file.path())
        .await
        .map_err(|error| format!("{error:?}"))
}

fn restore_record(id: &str, case: &Value, stamp: &str) -> Value {
    json!({
        "id": id, "project_id": case["project"], "is_global": false, "type": "fact",
        "content": case["content"], "source": "user", "tags": [],
        "rationale": "Restored rationale", "created_at": stamp, "updated_at": stamp
    })
}

async fn query(db: &RunDatabase, sql: String) -> Vec<Value> {
    let url = db.url().to_owned();
    tokio::task::spawn_blocking(move || {
        connect_readwrite_without_grant(&url)
            .expect("open private test database")
            .query(&sql, &[])
            .expect("query test rows")
            .iter()
            .map(|row| serde_json::from_str(row.get::<_, &str>(0)).expect("row JSON"))
            .collect()
    })
    .await
    .expect("query task")
}

async fn row(db: &RunDatabase, id: &str) -> Value {
    query(
        db,
        format!(
            "SELECT jsonb_build_object('live', deleted_at IS NULL, 'rationale', rationale,
                 'created_at', created_at, 'is_global', is_global)::text
             FROM memories WHERE id = '{id}'"
        ),
    )
    .await
    .pop()
    .unwrap_or(Value::Null)
}

/// Rows a wake marked: a cleared dream stamp and a raised due version.
async fn due(db: &RunDatabase, subject: &str) -> Vec<String> {
    query(
        db,
        format!(
            "SELECT to_jsonb(id::text)::text FROM memories
             WHERE dream_due_version > 0 AND last_dreamed_at IS NULL AND id <> '{subject}'
             ORDER BY id"
        ),
    )
    .await
    .iter()
    .map(|id| id.as_str().expect("due id").to_owned())
    .collect()
}

/// Write one memory through a create path that has no mark-due handle, then move it in time.
async fn precreate(db: &RunDatabase, case: &Value, update: &str) -> String {
    let family = started(db, None).await;
    let reply = create_tool(&family, case).await;
    let id = reply["memory"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("precreate {}: {reply}", case["name"]))
        .to_owned();
    execute(
        db,
        format!("UPDATE memories SET {update} WHERE id = '{id}'"),
    )
    .await;
    id
}

async fn seed_review_session(db: &RunDatabase, project: &str) -> String {
    let lesson: Value =
        serde_json::from_str(include_str!("fixtures/mem4/record_review_lesson.json"))
            .expect("recorded lesson oracle");
    assert_eq!(text(&lesson["project"]), project, "lesson project");
    let session = text(&lesson["session"]).to_owned();
    let task = text(&lesson["task"]);
    execute(
        db,
        format!(
            "INSERT INTO users (id, email, name, password_hash)
                VALUES ('{USER}', 'mark-due@example.test', 'mark-due', 'mark-due');
             INSERT INTO machines (id, hostname, owner_user_id)
                VALUES ('{MACHINE}', 'mark-due-host', '{USER}');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id)
                VALUES ('{session}', 'mark-due-session', '{MACHINE}', 'claude', '{project}');
             INSERT INTO tasks (id, project_id, title, seq_num, claimed_by_session_id)
                VALUES ('{task}', '{project}', 'Lesson provenance', 1, '{session}');"
        ),
    )
    .await;
    session
}

fn basic_lesson_arguments() -> Value {
    let lesson: Value =
        serde_json::from_str(include_str!("fixtures/mem4/record_review_lesson.json"))
            .expect("recorded lesson oracle");
    lesson["cases"]
        .as_array()
        .expect("lesson cases")
        .iter()
        .find(|case| case["name"] == "basic")
        .expect("basic lesson case")["arguments"]
        .clone()
}

/// One mismatch: case, what was compared, actual, expected.
type Mismatch = (String, &'static str, Value, Value);

fn check(
    mismatches: &mut Vec<Mismatch>,
    case: &str,
    what: &'static str,
    actual: Value,
    expected: Value,
) {
    if actual != expected {
        mismatches.push((case.to_owned(), what, actual, expected));
    }
}

/// Run one recorded case and return the ID of the memory its write stored.
async fn run_case(
    db: &RunDatabase,
    case: &Value,
    mismatches: &mut Vec<Mismatch>,
) -> Option<String> {
    let name = text(&case["name"]);
    let mark_due = Arc::new(MarkDue::new(
        pool(db.url()),
        recorded_vectors(case),
        MarkDueConfig {
            enabled: case["flag"].as_bool().expect("recorded flag"),
            sweep: DreamSweepConfig::default(),
        },
    ));
    let subject = match name {
        "created_top_k_cut" => {
            let family = started(db, Some(Arc::clone(&mark_due))).await;
            let (status, body) = create_http(&family, case).await;
            check(
                mismatches,
                name,
                "HTTP status",
                json!(status.as_u16()),
                json!(201),
            );
            body["id"].as_str().map(str::to_owned)
        }
        "deduped" => {
            let existing = precreate(
                db,
                case,
                &format!("created_at = '{RECENT}', updated_at = '{RECENT}'"),
            )
            .await;
            let family = started(db, Some(Arc::clone(&mark_due))).await;
            let reply = create_tool(&family, case).await;
            check(
                mismatches,
                name,
                "deduped onto",
                reply["memory"]["id"].clone(),
                json!(existing),
            );
            Some(existing)
        }
        "reactivated_anchor" => {
            let hidden = precreate(
                db,
                case,
                "created_at = '2026-05-01T00:00:00+00:00', \
                 updated_at = '2026-05-01T00:00:00+00:00', \
                 deleted_at = '2026-05-01T00:00:00+00:00'",
            )
            .await;
            let family = started(db, Some(Arc::clone(&mark_due))).await;
            let reply = create_tool(&family, case).await;
            check(
                mismatches,
                name,
                "reactivated",
                reply["memory"]["id"].clone(),
                json!(hidden),
            );
            check(
                mismatches,
                name,
                "live after",
                row(db, &hidden).await["live"].clone(),
                json!(true),
            );
            Some(hidden)
        }
        "updated" => {
            execute(
                db,
                format!(
                    "INSERT INTO memories (id, project_id, is_global, memory_type, content,
                         source_type, tags, rationale, created_at, updated_at)
                     VALUES ('{RESTORED_OVER}', '{}', false, 'fact', '{}', 'user', '[]'::jsonb,
                         'Live before restore.', '{RECENT}', '{RECENT}')",
                    text(&case["project"]),
                    text(&case["content"]),
                ),
            )
            .await;
            let family = started(db, Some(Arc::clone(&mark_due))).await;
            let restored = restore(
                &family,
                &[restore_record(
                    RESTORED_OVER,
                    case,
                    "2100-01-01T00:00:00+00:00",
                )],
            )
            .await;
            check(
                mismatches,
                name,
                "restore",
                json!(restored),
                json!({"Ok": 1}),
            );
            check(
                mismatches,
                name,
                "restore updated the row",
                row(db, RESTORED_OVER).await["rationale"].clone(),
                json!("Restored rationale"),
            );
            Some(RESTORED_OVER.to_owned())
        }
        "restored_old_anchor" => {
            let family = started(db, Some(Arc::clone(&mark_due))).await;
            let stamp = text(&case["created_at"]);
            let restored = restore(&family, &[restore_record(RESTORED_NEW, case, stamp)]).await;
            check(
                mismatches,
                name,
                "restore",
                json!(restored),
                json!({"Ok": 1}),
            );
            check(
                mismatches,
                name,
                "restored live",
                row(db, RESTORED_NEW).await["live"].clone(),
                json!(true),
            );
            Some(RESTORED_NEW.to_owned())
        }
        "review_lesson" => {
            let project = text(&case["project"]);
            let session = seed_review_session(db, project).await;
            let family = started(db, Some(Arc::clone(&mark_due))).await;
            let caller = ToolContext {
                session_id: Some(session.clone()),
                project_id: Some(project.into()),
                caller: Some(ToolCaller::Session {
                    session_id: session,
                    user_id: Some(USER.into()),
                    project_id: project.into(),
                }),
                ..ToolContext::default()
            };
            let reply = family
                .write_tool_fixture("record_review_lesson", &caller, basic_lesson_arguments())
                .await
                .unwrap_or(Value::Null);
            check(
                mismatches,
                name,
                "lesson recorded",
                reply["success"].clone(),
                json!(true),
            );
            let id = reply["lesson_id"].as_str().map(str::to_owned);
            if let Some(id) = &id {
                let stored = query(
                    db,
                    format!("SELECT to_jsonb(content)::text FROM memories WHERE id = '{id}'"),
                )
                .await;
                check(
                    mismatches,
                    name,
                    "lesson content",
                    json!(stored),
                    json!([case["content"]]),
                );
            }
            id
        }
        _ => {
            let family = started(db, Some(Arc::clone(&mark_due))).await;
            let reply = create_tool(&family, case).await;
            check(
                mismatches,
                name,
                "created",
                reply["success"].clone(),
                json!(true),
            );
            check(
                mismatches,
                name,
                "scope",
                reply["memory"]["is_global"].clone(),
                case["is_global"].clone(),
            );
            reply["memory"]["id"].as_str().map(str::to_owned)
        }
    };
    mark_due.drain().await;
    subject
}

#[tokio::test]
async fn restore_upload_marks_older_related_memories_due_before_replying() {
    let recording = recording();
    let case = recording["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["name"] == "restored_old_anchor")
        .unwrap();
    let db = database(false).await;
    execute(&db, seed_sql(&recording)).await;
    let mark_due = Arc::new(MarkDue::new(
        pool(db.url()),
        recorded_vectors(case),
        MarkDueConfig {
            enabled: true,
            sweep: DreamSweepConfig::default(),
        },
    ));
    let mut extensions = Extensions::new();
    extensions.insert_shared(mark_due);
    let mut epoch = ConfigEpoch::unpublished();
    epoch.revision = 1;
    let context = context_with_extensions(pool(db.url()), epoch, extensions);
    let family = MemoryFamily::serve_records(true);
    RouteFamily::<()>::start(&family, &context).await.unwrap();
    let restored = restore_record(RESTORED_NEW, case, text(&case["created_at"]));
    assert_eq!(
        upload_restore(&family, format!("{restored}\n")).await["restored"],
        1
    );
    assert_eq!(json!(due(&db, RESTORED_NEW).await), case["due"]);
}

#[tokio::test]
async fn write_mark_due_matches_python() {
    let recording = recording();
    let seed = seed_sql(&recording);
    let mut mismatches = Vec::new();
    for case in recording["cases"].as_array().expect("recorded cases") {
        let name = text(&case["name"]);
        let db = database(false).await;
        execute(&db, seed.clone()).await;
        let Some(subject) = run_case(&db, case, &mut mismatches).await else {
            mismatches.push((
                name.to_owned(),
                "write stored a memory",
                Value::Null,
                json!(true),
            ));
            continue;
        };
        let expected: BTreeSet<&str> = case["due"]
            .as_array()
            .expect("recorded due rows")
            .iter()
            .map(text)
            .filter(|id| *id != SUBJECT)
            .collect();
        check(
            &mut mismatches,
            name,
            "due rows",
            json!(due(&db, &subject).await),
            json!(expected),
        );
    }
    assert!(
        mismatches.is_empty(),
        "{} mark-due mismatches: {mismatches:#?}",
        mismatches.len()
    );
}

/// The recorded keyword hits came from a stand-in. This proves each recorded query and its
/// hit set against pg_search over the same rows, through the keyword channel the wake uses.
#[tokio::test]
async fn mark_due_keyword_hits_match_pg_search() {
    let recording = recording();
    let db = database(false).await;
    execute(&db, seed_sql(&recording)).await;
    let store = DreamStore::new(pool(db.url()));
    let limit = DreamSweepConfig::default().evidence_fetch_limit;
    let mut mismatches = Vec::new();
    let mut searched = 0;
    for case in recording["cases"].as_array().expect("recorded cases") {
        let name = text(&case["name"]);
        for search in case["searches"].as_array().expect("recorded searches") {
            searched += 1;
            // A global-only search records no project.
            let project = search["project"]
                .as_str()
                .map(|id| Uuid::parse_str(id).expect("recorded search project"));
            let scope = match (text(&search["scope"]), project) {
                ("global_only", _) => DreamScope::Global,
                ("project_only", Some(project)) => DreamScope::Project(project),
                (scope, _) => panic!("{name}: unrecorded scope {scope}"),
            };
            let (query, hits) =
                related_keyword_fixture(&store, text(&case["content"]), scope, limit)
                    .await
                    .unwrap_or_else(|error| panic!("{name}: keyword search failed: {error}"));
            check(
                &mut mismatches,
                name,
                "query",
                json!(query),
                search["query"].clone(),
            );
            let subject = [SUBJECT, case["memory_id"].as_str().unwrap_or(SUBJECT)];
            let expected: BTreeSet<&str> = search["ids"]
                .as_array()
                .expect("recorded hit ids")
                .iter()
                .map(text)
                .filter(|id| !subject.contains(id))
                .collect();
            let actual: BTreeSet<String> = hits.iter().map(Uuid::to_string).collect();
            check(
                &mut mismatches,
                name,
                "keyword hits",
                json!(actual),
                json!(expected),
            );
        }
    }
    assert_eq!(searched, 6, "recorded searches");
    assert!(
        mismatches.is_empty(),
        "{} keyword mismatches: {mismatches:#?}",
        mismatches.len()
    );
}
